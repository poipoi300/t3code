//! The host session: the account's tokens in secure storage, and the host actions that answer
//! from it.
use super::sign_in::{SignInController, TokenFailure, session_from_tokens, token_request};
use super::{ManagedAuthConfig, SignInError, SignInOutcome, SignInStart};
use crate::authorization::Sensitive;
use crate::persistence::{Record, load_record, save_record};
use crate::platform::{
    CloudSessionIdentity, HostAction, HostReply, Platform, PlatformError, StorageArea, StorageKey,
    StorageWrite,
};
use futures::future::{FutureExt, LocalBoxFuture};
use serde::{Deserialize, Serialize};
use std::rc::Rc;

const KIND: &str = "managed-auth-session";
const RECORD: &str = "current";
/// A token is renewed this long before it expires, as the relay token cache does.
const REFRESH_SKEW_MS: u64 = 60_000;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SessionError {
    #[error("the saved session could not be read")]
    Storage,
    #[error("the saved session is damaged")]
    Corrupt,
    #[error("T3 Connect sign-in is not configured")]
    NotConfigured,
}

impl From<SessionError> for PlatformError {
    fn from(error: SessionError) -> Self {
        match error {
            SessionError::NotConfigured => PlatformError::Unsupported(error.to_string()),
            SessionError::Storage | SessionError::Corrupt => {
                PlatformError::Storage(error.to_string())
            }
        }
    }
}

/// The signed-in account's tokens. Never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct HostSession {
    pub account_id: String,
    access_token: Sensitive<String>,
    refresh_token: Option<Sensitive<String>>,
    pub expires_at_epoch_ms: u64,
}

impl std::fmt::Debug for HostSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HostSession([REDACTED])")
    }
}

impl HostSession {
    pub(super) fn new(
        account_id: String,
        access_token: String,
        refresh_token: Option<String>,
        expires_at_epoch_ms: u64,
    ) -> Self {
        Self {
            account_id,
            access_token: Sensitive(access_token),
            refresh_token: refresh_token.map(Sensitive),
            expires_at_epoch_ms,
        }
    }

    pub fn access_token(&self) -> &str {
        self.access_token.expose()
    }

    pub fn has_refresh_token(&self) -> bool {
        self.refresh_token.is_some()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stored {
    account_id: String,
    access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
    expires_at_epoch_ms: u64,
}

/// The host session in the platform's secure storage.
#[derive(Clone)]
pub struct HostSessionStore {
    platform: Rc<dyn Platform>,
}

impl HostSessionStore {
    pub fn new(platform: Rc<dyn Platform>) -> Self {
        Self { platform }
    }

    fn key() -> StorageKey {
        StorageKey::new(KIND, None, RECORD)
    }

    /// The saved session; `None` is a confirmed absence, not a failed read.
    pub async fn load(&self) -> Result<Option<HostSession>, SessionError> {
        match load_record::<Stored>(&*self.platform, StorageArea::Secure, &Self::key(), 1).await {
            Ok(None) => Ok(None),
            Ok(Some(record)) => {
                let stored = record.payload;
                Ok(Some(HostSession::new(
                    stored.account_id,
                    stored.access_token,
                    stored.refresh_token,
                    stored.expires_at_epoch_ms,
                )))
            }
            Err(crate::persistence::PersistenceError::Platform(_)) => Err(SessionError::Storage),
            Err(_) => Err(SessionError::Corrupt),
        }
    }

    pub async fn save(&self, session: &HostSession) -> Result<(), SessionError> {
        let record = Record::new(
            KIND,
            None,
            RECORD,
            1,
            Stored {
                account_id: session.account_id.clone(),
                access_token: session.access_token.expose().clone(),
                refresh_token: session
                    .refresh_token
                    .as_ref()
                    .map(|token| token.expose().clone()),
                expires_at_epoch_ms: session.expires_at_epoch_ms,
            },
        );
        save_record(&*self.platform, StorageArea::Secure, &record)
            .await
            .map_err(|_| SessionError::Storage)
    }

    /// Removes the session; one that is already gone is success.
    pub async fn clear(&self) -> Result<(), SessionError> {
        self.platform
            .write(
                StorageArea::Secure,
                vec![StorageWrite {
                    key: Self::key(),
                    value: None,
                }],
            )
            .await
            .map_err(|_| SessionError::Storage)
    }
}

struct Inner {
    platform: Rc<dyn Platform>,
    config: Option<ManagedAuthConfig>,
    controller: Option<SignInController>,
    store: HostSessionStore,
    changed: Rc<dyn Fn()>,
    /// One renewal at a time: a second reader waits and finds the new token.
    renewal: futures::lock::Mutex<()>,
}

/// The managed sign-in and the host session it keeps.
///
/// `changed` is called after every change to who is signed in (a finished sign-in, a sign-out,
/// a session the provider revoked). The shell makes it emit `PlatformEvent::CredentialsChanged`,
/// which is what runs the account follower's cleanup.
#[derive(Clone)]
pub struct ManagedSession {
    inner: Rc<Inner>,
}

impl std::fmt::Debug for ManagedSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ManagedSession")
    }
}

impl ManagedSession {
    pub fn new(
        platform: Rc<dyn Platform>,
        config: Option<ManagedAuthConfig>,
        changed: Rc<dyn Fn()>,
    ) -> Self {
        Self {
            inner: Rc::new(Inner {
                controller: config
                    .clone()
                    .map(|config| SignInController::new(platform.clone(), config)),
                store: HostSessionStore::new(platform.clone()),
                platform,
                config,
                changed,
                renewal: futures::lock::Mutex::new(()),
            }),
        }
    }

    /// Whether sign-in is configured at all.
    pub fn is_configured(&self) -> bool {
        self.inner.config.is_some()
    }

    fn controller(&self) -> Result<&SignInController, SignInError> {
        self.inner
            .controller
            .as_ref()
            .ok_or(SignInError::NotConfigured)
    }

    pub fn begin_sign_in(
        &self,
        return_to: &str,
        redirect: Option<&str>,
    ) -> Result<SignInStart, SignInError> {
        self.controller()?.begin(return_to, redirect)
    }

    pub fn cancel_sign_in(&self, state: &str) {
        if let Some(controller) = &self.inner.controller {
            controller.cancel(state);
        }
    }

    /// Finishes the sign-in `callback` returns to, saves the session and announces it.
    pub async fn complete_sign_in(&self, callback: &str) -> Result<SignInOutcome, SignInError> {
        let outcome = self.controller()?.complete(callback).await?;
        self.inner
            .store
            .save(&outcome.session)
            .await
            .map_err(|_| SignInError::Storage)?;
        (self.inner.changed)();
        Ok(outcome)
    }

    /// Forgets the session and announces it. The provider is not told: the tokens are only
    /// dropped here.
    pub async fn sign_out(&self) -> Result<(), SessionError> {
        if let Some(controller) = &self.inner.controller {
            controller.cancel_all();
        }
        self.inner.store.clear().await?;
        (self.inner.changed)();
        Ok(())
    }

    /// Who is signed in: `Ok(None)` only when the saved session was read and is absent (or has
    /// ended). A read that fails is an error, which the client does not take for a sign-out.
    pub async fn identity(&self) -> Result<Option<CloudSessionIdentity>, PlatformError> {
        if self.inner.config.is_none() {
            return Err(SessionError::NotConfigured.into());
        }
        Ok(self
            .inner
            .store
            .load()
            .await?
            .map(|session| CloudSessionIdentity {
                account_id: session.account_id,
            }))
    }

    /// The account's current token, renewed first when it is about to expire. `Ok(None)` when
    /// nobody is signed in, or the provider ended the session; an unreachable provider is an
    /// error and leaves the session alone.
    pub async fn token(&self) -> Result<Option<String>, PlatformError> {
        let config = self
            .inner
            .config
            .as_ref()
            .ok_or(SessionError::NotConfigured)?;
        let fresh = |session: &HostSession, now: u64| {
            session.expires_at_epoch_ms.saturating_sub(now) > REFRESH_SKEW_MS
        };
        let now = self.inner.platform.now_epoch_ms();
        match self.inner.store.load().await? {
            None => return Ok(None),
            Some(session) if fresh(&session, now) => {
                return Ok(Some(session.access_token().to_owned()));
            }
            Some(_) => {}
        }
        let _renewal = self.inner.renewal.lock().await;
        // Another reader may have renewed it while this one waited.
        let Some(session) = self.inner.store.load().await? else {
            return Ok(None);
        };
        let now = self.inner.platform.now_epoch_ms();
        if fresh(&session, now) {
            return Ok(Some(session.access_token().to_owned()));
        }
        let Some(refresh_token) = session.refresh_token.as_ref() else {
            self.end_session().await?;
            return Ok(None);
        };
        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "refresh_token")
            .append_pair("refresh_token", refresh_token.expose())
            .append_pair("client_id", &config.client_id)
            .finish();
        match token_request(&self.inner.platform, config, form).await {
            Ok(tokens) => {
                let mut renewed = session_from_tokens(&tokens, now)
                    .map_err(|error| PlatformError::InvalidData(error.to_string()))?;
                if renewed.account_id != session.account_id {
                    return Err(PlatformError::InvalidData(
                        "the renewed session names another account".into(),
                    ));
                }
                // A provider that does not rotate refresh tokens leaves the old one valid.
                if renewed.refresh_token.is_none() {
                    renewed.refresh_token.clone_from(&session.refresh_token);
                }
                self.inner.store.save(&renewed).await?;
                Ok(Some(renewed.access_token().to_owned()))
            }
            Err(TokenFailure::Grant) => {
                self.end_session().await?;
                Ok(None)
            }
            Err(TokenFailure::Rejected(status)) => Err(PlatformError::Network(format!(
                "the identity provider refused to renew the session (HTTP {status})"
            ))),
            Err(TokenFailure::Network) => Err(PlatformError::Network(
                "the identity provider could not be reached".into(),
            )),
            Err(TokenFailure::Invalid) => Err(PlatformError::InvalidData(
                "the identity provider's answer was not a token response".into(),
            )),
        }
    }

    /// The provider ended the session: drop it and say so, as an explicit sign-out does.
    async fn end_session(&self) -> Result<(), SessionError> {
        self.inner.store.clear().await?;
        (self.inner.changed)();
        Ok(())
    }

    /// The host's answer to `CloudIdentity` and `CloudToken`, `None` for every other action. A
    /// shell's host extension calls this first.
    pub fn host_action(
        &self,
        action: &HostAction,
    ) -> Option<LocalBoxFuture<'static, Result<HostReply, PlatformError>>> {
        let this = self.clone();
        match action {
            HostAction::CloudIdentity => Some(
                async move {
                    Ok(HostReply::Text(
                        this.identity().await?.map(|identity| identity.account_id),
                    ))
                }
                .boxed_local(),
            ),
            HostAction::CloudToken => {
                Some(async move { Ok(HostReply::Text(this.token().await?)) }.boxed_local())
            }
            _ => None,
        }
    }
}
