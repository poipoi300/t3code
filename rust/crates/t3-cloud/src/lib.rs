//! Native remote connectivity services. Does not target wasm32-unknown-unknown.
pub mod api;
pub mod cloud;
pub mod crypto;
pub mod direct;
pub mod guest;
pub mod http;
pub mod link_requests;
pub mod managed;
pub mod oauth;
#[cfg(feature = "orchestration")]
pub mod orchestration;
pub mod peer;
pub mod reachability;
pub mod relay_client;
pub mod remote;
pub mod retry;
pub mod store;
pub mod tunnel;

use serde::{Deserialize, Serialize};
use std::{fmt, sync::Arc};
use zeroize::Zeroizing;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    Unauthorized,
    Forbidden,
    Rejected,
    Unavailable,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("remote request failed ({rejection:?})")]
    Remote {
        rejection: Rejection,
        retry_after_ms: Option<u64>,
    },
    #[error("managed endpoint is unavailable")]
    EndpointUnavailable { status: managed::EndpointStatus },
    #[error("invalid remote configuration")]
    Configuration,
    #[error("remote proof rejected")]
    Proof,
    #[error("remote proof replayed")]
    Replay,
    #[error("secret storage operation failed")]
    Storage,
    #[error("remote response has an invalid shape")]
    Protocol,
    #[error("remote MCP call refused ({code:?})")]
    PeerFailure {
        code: t3_contracts::orchestrator_mcp::OrchestratorMcpFailureCode,
    },
    #[error("environment is not linked")]
    NotLinked,
    #[error("remote operation was superseded")]
    Superseded,
    #[error("remote operation is disabled")]
    Disabled,
    #[error("remote identity or capabilities do not match")]
    Identity,
    #[error("remote credential expired")]
    Expired,
    #[error("cloud authorization must be renewed by signing in")]
    LoginRequired,
    #[error("guest access rejected ({0:?})")]
    Guest(guest::GuestFailure),
    #[error("owned connector process failed")]
    Process,
    #[error("connection I/O failed")]
    Io,
}

impl Error {
    /// What a log line may say about this error. Every variant is a closed classification, so the
    /// log names the variant and the closed reason, status or code it carries (the rejection, the
    /// managed endpoint's status, the peer's failure code, the guest failure), never a message.
    /// The match is exhaustive on purpose: a new variant must be classified before it is logged.
    pub fn loggable(&self) -> t3_contracts::log_safe::LogText {
        use t3_contracts::log_safe::LogText;
        LogText::new(match self {
            Self::Remote {
                rejection,
                retry_after_ms,
            } => match retry_after_ms {
                Some(ms) => format!("remote request failed ({rejection:?}, retry after {ms} ms)"),
                None => format!("remote request failed ({rejection:?})"),
            },
            // `Failed` carries the connector's own text, so only the state is named.
            Self::EndpointUnavailable { status } => format!(
                "managed endpoint is unavailable ({})",
                match status {
                    managed::EndpointStatus::Disabled => "disabled",
                    managed::EndpointStatus::Running { .. } => "running",
                    managed::EndpointStatus::Failed { .. } => "failed",
                    managed::EndpointStatus::Unsupported { .. } => "unsupported",
                }
            ),
            Self::Configuration => "invalid remote configuration".to_owned(),
            Self::Proof => "remote proof rejected".to_owned(),
            Self::Replay => "remote proof replayed".to_owned(),
            Self::Storage => "secret storage operation failed".to_owned(),
            Self::Protocol => "remote response has an invalid shape".to_owned(),
            Self::PeerFailure { code } => format!("remote MCP call refused ({code:?})"),
            Self::NotLinked => "environment is not linked".to_owned(),
            Self::Superseded => "remote operation was superseded".to_owned(),
            Self::Disabled => "remote operation is disabled".to_owned(),
            Self::Identity => "remote identity or capabilities do not match".to_owned(),
            Self::Expired => "remote credential expired".to_owned(),
            Self::LoginRequired => "cloud authorization must be renewed".to_owned(),
            Self::Guest(failure) => format!("guest access rejected ({failure:?})"),
            Self::Process => "owned connector process failed".to_owned(),
            Self::Io => "connection I/O failed".to_owned(),
        })
    }
}

/// Explicit exposure is required at serialization or transport boundaries.
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(#[serde(with = "secret_serde")] Zeroizing<String>);
impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(Zeroizing::new(value.into()))
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}
impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}
mod secret_serde {
    use super::*;
    pub fn serialize<S: serde::Serializer>(v: &str, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(v)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> std::result::Result<Zeroizing<String>, D::Error> {
        String::deserialize(d).map(Zeroizing::new)
    }
}

pub trait Clock: Send + Sync {
    fn now_ms(&self) -> i64;
}
pub struct SystemClock;
impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        chrono::Utc::now().timestamp_millis()
    }
}
pub type SharedClock = Arc<dyn Clock>;
pub(crate) fn iso(ms: i64) -> Result<String> {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .ok_or(Error::Protocol)
}
pub(crate) fn decode<T: serde::de::DeserializeOwned>(v: serde_json::Value) -> Result<T> {
    serde_json::from_value(v).map_err(|_| Error::Protocol)
}
pub(crate) fn encode<T: Serialize>(v: &T) -> Result<serde_json::Value> {
    serde_json::to_value(v).map_err(|_| Error::Protocol)
}
pub(crate) fn text(value: impl Into<String>) -> t3_contracts::base_schemas::TrimmedNonEmptyString {
    t3_contracts::base_schemas::TrimmedNonEmptyString(value.into())
}
