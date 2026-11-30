//! The sign-in controller: starts a sign-in (state, nonce and PKCE verifier), and completes it
//! from the return URL the provider sent the user back with.
use super::{HostSession, ManagedAuthConfig};
use crate::authorization::Sensitive;
use crate::platform::{Credentials, HttpRequest, Platform};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::Digest;
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};
use url::Url;

/// Sign-ins started and not yet finished; beyond this the oldest is dropped.
const MAX_PENDING: usize = 16;
const MAX_TOKEN_RESPONSE_BYTES: usize = 64 * 1024;
/// Without an `exp` or `expires_in`, a token is treated as short-lived.
const FALLBACK_LIFETIME_MS: u64 = 5 * 60 * 1000;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SignInError {
    #[error("T3 Connect sign-in is not configured")]
    NotConfigured,
    #[error("that return address is not allowed")]
    InvalidReturn,
    #[error("that destination is not inside the app")]
    InvalidRedirect,
    #[error("the sign-in returned to an address that was not allowed")]
    ForeignReturn,
    #[error("the sign-in return carried no state")]
    MissingState,
    #[error("the sign-in return does not match a sign-in in progress")]
    UnknownState,
    #[error("the sign-in expired; start again")]
    Expired,
    #[error("the sign-in was cancelled")]
    Cancelled,
    #[error("the identity provider refused the sign-in ({0})")]
    Provider(String),
    #[error("the sign-in return carried no authorization code")]
    MissingCode,
    #[error("the sign-in return repeats a parameter")]
    Ambiguous,
    #[error("no secure random source is available")]
    Random,
    #[error("the identity provider could not be reached")]
    Network,
    #[error("the identity provider refused the authorization code (HTTP {0})")]
    Rejected(u16),
    #[error("the identity provider's answer was not valid: {0}")]
    InvalidTokens(&'static str),
    #[error("the sign-in answer was for a different request")]
    NonceMismatch,
    #[error("the sign-in answer came from a different issuer")]
    IssuerMismatch,
    #[error("the sign-in answer was for a different client")]
    AudienceMismatch,
    #[error("the sign-in answer had already expired")]
    TokenExpired,
    #[error("the session could not be saved")]
    Storage,
}

/// A sign-in the shell has to send the user to.
#[derive(Clone, PartialEq, Eq)]
pub struct SignInStart {
    /// Where to send the user's browser.
    pub authorize_url: String,
    /// Identifies this sign-in: pass it to [`SignInController::cancel`].
    pub state: String,
}

impl std::fmt::Debug for SignInStart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SignInStart([REDACTED])")
    }
}

/// A finished sign-in: the session to keep, and the in-app destination to show next.
#[derive(Clone)]
pub struct SignInOutcome {
    pub session: HostSession,
    pub redirect: String,
}

impl std::fmt::Debug for SignInOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignInOutcome")
            .field("redirect", &self.redirect)
            .finish_non_exhaustive()
    }
}

struct Pending {
    nonce: String,
    verifier: Sensitive<String>,
    return_to: String,
    redirect: String,
    started_ms: u64,
    /// Orders sign-ins started in the same millisecond.
    sequence: u64,
}

#[derive(Clone)]
pub struct SignInController {
    platform: Rc<dyn Platform>,
    config: ManagedAuthConfig,
    pending: Rc<RefCell<BTreeMap<String, Pending>>>,
    started: Rc<std::cell::Cell<u64>>,
}

impl std::fmt::Debug for SignInController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SignInController")
    }
}

impl SignInController {
    pub fn new(platform: Rc<dyn Platform>, config: ManagedAuthConfig) -> Self {
        Self {
            platform,
            config,
            pending: Rc::default(),
            started: Rc::default(),
        }
    }

    fn random_token(&self) -> Result<String, SignInError> {
        let bytes = self
            .platform
            .random_bytes(32)
            .map_err(|_| SignInError::Random)?;
        // A source that hands back anything but 32 bytes is not one to trust.
        if bytes.len() != 32 {
            return Err(SignInError::Random);
        }
        Ok(URL_SAFE_NO_PAD.encode(bytes))
    }

    /// Starts a sign-in that returns to `return_to` (an address on the return allowlist) and
    /// then shows `redirect` (an allowlisted in-app path; `None` is the default one).
    pub fn begin(
        &self,
        return_to: &str,
        redirect: Option<&str>,
    ) -> Result<SignInStart, SignInError> {
        let return_url = Url::parse(return_to).map_err(|_| SignInError::InvalidReturn)?;
        if return_url.query().is_some() || !self.config.returns.allows(&return_url) {
            return Err(SignInError::InvalidReturn);
        }
        let redirect = self
            .config
            .redirects
            .resolve(redirect)
            .ok_or(SignInError::InvalidRedirect)?;
        let state = self.random_token()?;
        let nonce = self.random_token()?;
        let verifier = self.random_token()?;
        let challenge = URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(verifier.as_bytes()));
        let now = self.platform.monotonic_ms();
        let return_to = return_url.to_string();
        let mut authorize = Url::parse(&format!("{}/oauth/authorize", self.config.issuer))
            .map_err(|_| SignInError::NotConfigured)?;
        authorize
            .query_pairs_mut()
            .append_pair("client_id", &self.config.client_id)
            .append_pair("redirect_uri", &return_to)
            .append_pair("response_type", "code")
            .append_pair("scope", &self.config.scopes.join(" "))
            .append_pair("state", &state)
            .append_pair("nonce", &nonce)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256");
        {
            let mut pending = self.pending.borrow_mut();
            pending.retain(|_, entry| !self.expired(entry, now));
            while pending.len() >= MAX_PENDING {
                let Some(oldest) = pending
                    .iter()
                    .min_by_key(|(_, entry)| entry.sequence)
                    .map(|(state, _)| state.clone())
                else {
                    break;
                };
                pending.remove(&oldest);
            }
            pending.insert(
                state.clone(),
                Pending {
                    nonce,
                    verifier: Sensitive(verifier),
                    return_to,
                    redirect,
                    started_ms: now,
                    sequence: self.started.replace(self.started.get() + 1),
                },
            );
        }
        Ok(SignInStart {
            authorize_url: authorize.to_string(),
            state,
        })
    }

    fn expired(&self, pending: &Pending, now: u64) -> bool {
        now.saturating_sub(pending.started_ms) >= self.config.state_ttl_ms
    }

    /// Abandons the sign-in `state` identifies: a return that arrives later is refused.
    pub fn cancel(&self, state: &str) {
        self.pending.borrow_mut().remove(state);
    }

    /// Abandons every sign-in in progress.
    pub fn cancel_all(&self) {
        self.pending.borrow_mut().clear();
    }

    /// How many sign-ins are waiting for their return.
    pub fn in_progress(&self) -> usize {
        self.pending.borrow().len()
    }

    /// Completes the sign-in the provider returned the user to `callback` for.
    ///
    /// The order is the security argument: the address must be an allowed return before
    /// anything in it is read; the state is taken out of the pending set the first time it is
    /// seen, so no later step can leave it replayable; and only then is the code exchanged.
    pub async fn complete(&self, callback: &str) -> Result<SignInOutcome, SignInError> {
        let url = Url::parse(callback).map_err(|_| SignInError::ForeignReturn)?;
        if !self.config.returns.allows(&url) {
            return Err(SignInError::ForeignReturn);
        }
        let mut state = None;
        let mut code = None;
        let mut error = None;
        for (key, value) in url.query_pairs() {
            let slot = match key.as_ref() {
                "state" => &mut state,
                "code" => &mut code,
                "error" => &mut error,
                _ => continue,
            };
            if slot.replace(value.into_owned()).is_some() {
                return Err(SignInError::Ambiguous);
            }
        }
        let state = state
            .filter(|state| !state.is_empty())
            .ok_or(SignInError::MissingState)?;
        let pending = self
            .pending
            .borrow_mut()
            .remove(&state)
            .ok_or(SignInError::UnknownState)?;
        if self.expired(&pending, self.platform.monotonic_ms()) {
            return Err(SignInError::Expired);
        }
        let started_return =
            Url::parse(&pending.return_to).map_err(|_| SignInError::ForeignReturn)?;
        let mut here = url.clone();
        here.set_query(None);
        if here != started_return {
            return Err(SignInError::ForeignReturn);
        }
        if let Some(error) = error {
            return Err(match error.as_str() {
                "access_denied" => SignInError::Cancelled,
                _ => SignInError::Provider(
                    error
                        .chars()
                        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
                        .take(64)
                        .collect(),
                ),
            });
        }
        let code = code
            .filter(|code| !code.is_empty() && code.len() <= 2048)
            .ok_or(SignInError::MissingCode)?;
        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "authorization_code")
            .append_pair("code", &code)
            .append_pair("redirect_uri", &pending.return_to)
            .append_pair("client_id", &self.config.client_id)
            .append_pair("code_verifier", pending.verifier.expose())
            .finish();
        let tokens = post_token(&self.platform, &self.config, form).await?;
        let now_ms = self.platform.now_epoch_ms();
        let session = session_from_tokens(&tokens, now_ms)?;
        let id_token = tokens
            .id_token
            .as_deref()
            .ok_or(SignInError::InvalidTokens("no ID token"))?;
        check_id_token(
            id_token,
            &self.config,
            &pending.nonce,
            &session.account_id,
            now_ms,
        )?;
        Ok(SignInOutcome {
            session,
            redirect: pending.redirect,
        })
    }
}

#[derive(serde::Deserialize)]
pub(super) struct TokenResponse {
    access_token: String,
    token_type: String,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
}

#[derive(serde::Deserialize)]
struct TokenError {
    #[serde(default)]
    error: String,
}

/// What the token endpoint said, with a refused grant told apart from a failed request.
pub(super) enum TokenFailure {
    /// The grant itself is no good (`invalid_grant`): a revoked or used code or refresh token.
    Grant,
    Rejected(u16),
    Network,
    Invalid,
}

pub(super) async fn token_request(
    platform: &Rc<dyn Platform>,
    config: &ManagedAuthConfig,
    form: String,
) -> Result<TokenResponse, TokenFailure> {
    let mut headers = BTreeMap::new();
    headers.insert(
        "content-type".to_owned(),
        "application/x-www-form-urlencoded".to_owned(),
    );
    headers.insert("accept".to_owned(), "application/json".to_owned());
    let response = platform
        .http(HttpRequest {
            method: "POST".into(),
            url: format!("{}/oauth/token", config.issuer),
            headers,
            body: form.into_bytes(),
            credentials: Credentials::Omit,
            max_response_bytes: MAX_TOKEN_RESPONSE_BYTES,
        })
        .await
        .map_err(|_| TokenFailure::Network)?;
    if response.status == 200 {
        return serde_json::from_slice(&response.body).map_err(|_| TokenFailure::Invalid);
    }
    let grant = matches!(response.status, 400 | 401)
        && serde_json::from_slice::<TokenError>(&response.body)
            .is_ok_and(|error| error.error == "invalid_grant");
    Err(if grant {
        TokenFailure::Grant
    } else if response.status >= 500 || response.status == 429 {
        TokenFailure::Network
    } else {
        TokenFailure::Rejected(response.status)
    })
}

async fn post_token(
    platform: &Rc<dyn Platform>,
    config: &ManagedAuthConfig,
    form: String,
) -> Result<TokenResponse, SignInError> {
    token_request(platform, config, form)
        .await
        .map_err(|failure| match failure {
            TokenFailure::Grant => SignInError::Rejected(400),
            TokenFailure::Rejected(status) => SignInError::Rejected(status),
            TokenFailure::Network => SignInError::Network,
            TokenFailure::Invalid => SignInError::InvalidTokens("not a token response"),
        })
}

fn jwt_claims(token: &str) -> Option<serde_json::Value> {
    let mut parts = token.split('.');
    let (_, payload, _, None) = (parts.next()?, parts.next()?, parts.next()?, parts.next()) else {
        return None;
    };
    let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    claims.is_object().then_some(claims)
}

/// The session a token response carries. The access token has to be a JWT whose `sub` is the
/// account, because that is what the relay reads it for.
pub(super) fn session_from_tokens(
    tokens: &TokenResponse,
    now_ms: u64,
) -> Result<HostSession, SignInError> {
    if !tokens.token_type.eq_ignore_ascii_case("bearer") || tokens.access_token.is_empty() {
        return Err(SignInError::InvalidTokens("not a bearer token"));
    }
    let account = crate::relay::relay_account_id(&tokens.access_token)
        .filter(|account| account.len() <= 256)
        .ok_or(SignInError::InvalidTokens(
            "the access token names no account",
        ))?;
    let expires_at = jwt_claims(&tokens.access_token)
        .and_then(|claims| claims["exp"].as_u64())
        .map(|exp| exp.saturating_mul(1000))
        .or_else(|| {
            tokens
                .expires_in
                .map(|seconds| now_ms.saturating_add(seconds.saturating_mul(1000)))
        })
        .unwrap_or_else(|| now_ms.saturating_add(FALLBACK_LIFETIME_MS));
    if expires_at <= now_ms {
        return Err(SignInError::TokenExpired);
    }
    Ok(HostSession::new(
        account,
        tokens.access_token.clone(),
        tokens
            .refresh_token
            .clone()
            .filter(|token| !token.is_empty()),
        expires_at,
    ))
}

/// Checks the ID token as OpenID Connect Core 3.1.3.7 asks of one received straight from the
/// token endpoint over TLS: issuer, audience, nonce and expiry. The signature is not checked,
/// which that section allows for this case; the access token is what the relay verifies.
fn check_id_token(
    id_token: &str,
    config: &ManagedAuthConfig,
    nonce: &str,
    account: &str,
    now_ms: u64,
) -> Result<(), SignInError> {
    let claims = jwt_claims(id_token).ok_or(SignInError::InvalidTokens("unreadable ID token"))?;
    if claims["iss"]
        .as_str()
        .is_none_or(|issuer| issuer.trim_end_matches('/') != config.issuer)
    {
        return Err(SignInError::IssuerMismatch);
    }
    let audience_ok = match &claims["aud"] {
        serde_json::Value::String(audience) => *audience == config.client_id,
        serde_json::Value::Array(audiences) => audiences
            .iter()
            .any(|audience| audience.as_str() == Some(config.client_id.as_str())),
        _ => false,
    };
    // A token that names an authorized party must name this client (OIDC Core 3.1.3.7, 4 and 5).
    let party_ok = match claims.get("azp") {
        None | Some(serde_json::Value::Null) => true,
        Some(azp) => azp.as_str() == Some(config.client_id.as_str()),
    };
    if !audience_ok || !party_ok {
        return Err(SignInError::AudienceMismatch);
    }
    if claims["nonce"].as_str() != Some(nonce) {
        return Err(SignInError::NonceMismatch);
    }
    if claims["exp"]
        .as_u64()
        .is_none_or(|exp| exp.saturating_mul(1000) <= now_ms)
    {
        return Err(SignInError::TokenExpired);
    }
    if claims["sub"].as_str() != Some(account) {
        return Err(SignInError::InvalidTokens(
            "the ID token names another account",
        ));
    }
    Ok(())
}
