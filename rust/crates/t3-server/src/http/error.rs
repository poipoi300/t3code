//! HTTP error envelopes shared by every route in this module.
use axum::{
    Json,
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::Value;
use std::hash::{BuildHasher, Hasher};
use t3_auth::Error;
use t3_contracts::log_safe::LogTag as _;
use t3_contracts::log_safe::{LogError as _, LogSafe};
use t3_contracts::{
    base_schemas::TrimmedNonEmptyString,
    environment_http::{self as h, EnvironmentInternalErrorReason as Internal},
};

/// A fully rendered failure. Credential-bearing routes always add `no-store`.
pub struct ApiError {
    status: StatusCode,
    body: Option<Value>,
    dpop_challenge: bool,
}

impl ApiError {
    pub fn json(status: StatusCode, body: impl serde::Serialize) -> Self {
        Self {
            status,
            body: Some(serde_json::to_value(body).unwrap_or(Value::Null)),
            dpop_challenge: false,
        }
    }
    pub fn challenge(mut self, challenge: bool) -> Self {
        self.dpop_challenge = challenge;
        self
    }
    pub fn internal(reason: Internal) -> Self {
        Self::internal_because(reason, None)
    }
    /// `failEnvironmentInternal`: the trace id the client receives is logged with the reason
    /// and the cause, so an operator can find the failure a user reports. The cause is already
    /// redacted (`source.loggable()`), so it keeps the error's own classification instead of
    /// being coerced to `dyn Error`, and nothing it carried can be quoted here.
    pub fn internal_because(reason: Internal, cause: Option<&dyn LogSafe>) -> Self {
        let trace_id = trace_id();
        match cause {
            Some(cause) => t3_contracts::log::error!(
                reason = reason.log_tag(),
                trace_id = trace_id_loggable(&trace_id),
                cause = cause,
                "environment api operation failed"
            ),
            None => t3_contracts::log::error!(
                reason = reason.log_tag(),
                trace_id = trace_id_loggable(&trace_id),
                "environment api operation failed"
            ),
        }
        Self::json(
            StatusCode::INTERNAL_SERVER_ERROR,
            h::EnvironmentInternalError {
                tag: h::EnvironmentInternalErrorTag::EnvironmentInternalError,
                code: h::EnvironmentInternalErrorCode::InternalError,
                reason,
                trace_id,
            },
        )
    }
    pub fn invalid_request(reason: h::EnvironmentRequestInvalidReason) -> Self {
        Self::json(
            StatusCode::BAD_REQUEST,
            h::EnvironmentRequestInvalidError {
                tag: h::EnvironmentRequestInvalidErrorTag::EnvironmentRequestInvalidError,
                code: h::EnvironmentRequestInvalidErrorCode::InvalidRequest,
                reason,
                trace_id: trace_id(),
            },
        )
    }
    pub fn forbidden_message(message: String) -> Self {
        Self::json(
            StatusCode::FORBIDDEN,
            h::EnvironmentHttpForbiddenError {
                tag: h::EnvironmentHttpForbiddenErrorTag::EnvironmentHttpForbiddenError,
                message,
            },
        )
    }
    /// Maps a `t3-auth` failure. `internal` is the reason the TypeScript route reports for
    /// failures that are not the caller's fault.
    pub fn from_auth(error: Error, internal: Internal) -> Self {
        match error {
            Error::Authorization(e) => Self::json(
                StatusCode::FORBIDDEN,
                h::EnvironmentScopeRequiredError {
                    tag: h::EnvironmentScopeRequiredErrorTag::EnvironmentScopeRequiredError,
                    code: h::EnvironmentScopeRequiredErrorCode::InsufficientScope,
                    required_scope: e.required_scope,
                    required_permission: e.required_permission,
                    trace_id: trace_id(),
                },
            ),
            Error::SelfRevocation => Self::json(
                StatusCode::FORBIDDEN,
                h::EnvironmentOperationForbiddenError {
                    tag:
                        h::EnvironmentOperationForbiddenErrorTag::EnvironmentOperationForbiddenError,
                    code: h::EnvironmentOperationForbiddenErrorCode::OperationForbidden,
                    reason: h::EnvironmentOperationForbiddenReason::CurrentSessionRevokeNotAllowed,
                    trace_id: trace_id(),
                },
            ),
            Error::InvalidScope => {
                Self::invalid_request(h::EnvironmentRequestInvalidReason::InvalidScope)
            }
            Error::ScopeNotGranted => {
                Self::invalid_request(h::EnvironmentRequestInvalidReason::ScopeNotGranted)
            }
            Error::PolicyRefused(message) => Self::forbidden_message(message),
            // A Connect device waiting for approval is not a credential failure: no recovery.
            Error::ConnectApprovalPending => Self::json(
                StatusCode::FORBIDDEN,
                Error::ConnectApprovalPending.connect_approval_pending_response(trace_id()),
            ),
            e if e.is_credential() => {
                let (reason, dpop_failure_reason) = match &e {
                    Error::MissingCredential => {
                        (h::EnvironmentAuthInvalidReason::MissingCredential, None)
                    }
                    Error::InvalidCredential {
                        dpop_failure_reason,
                        ..
                    } => (
                        h::EnvironmentAuthInvalidReason::InvalidCredential,
                        *dpop_failure_reason,
                    ),
                    _ => (h::EnvironmentAuthInvalidReason::InvalidCredential, None),
                };
                Self::json(
                    StatusCode::UNAUTHORIZED,
                    h::EnvironmentAuthInvalidError {
                        tag: h::EnvironmentAuthInvalidErrorTag::EnvironmentAuthInvalidError,
                        code: h::EnvironmentAuthInvalidErrorCode::AuthInvalid,
                        reason,
                        dpop_failure_reason,
                        trace_id: trace_id(),
                    },
                )
            }
            other => Self::internal_because(internal, Some(&other.loggable())),
        }
    }
    pub fn dpop_failed(&self) -> bool {
        self.status == StatusCode::UNAUTHORIZED
            && self
                .body
                .as_ref()
                .is_some_and(|b| b.get("dpopFailureReason").is_some())
    }
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = match self.body {
            Some(body) => (self.status, Json(body)).into_response(),
            None => self.status.into_response(),
        };
        no_store(&mut response);
        if self.dpop_challenge && self.status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert("www-authenticate", HeaderValue::from_static("DPoP"));
        }
        response
    }
}

pub fn no_store(response: &mut Response) {
    for (name, value) in t3_auth::environment::CREDENTIAL_RESPONSE_HEADERS {
        response
            .headers_mut()
            .insert(*name, HeaderValue::from_static(value));
    }
}

/// A 32-hex-digit identifier; the Rust server has no tracing span to take it from.
/// The trace id as a log value: 32 hex digits this server generated a moment ago.
fn trace_id_loggable(id: &TrimmedNonEmptyString) -> t3_contracts::log_safe::LogText {
    t3_contracts::log_safe::LogText::new(id.0.clone())
}

pub fn trace_id() -> TrimmedNonEmptyString {
    let state = std::collections::hash_map::RandomState::new();
    let part = |salt: u8| {
        let mut hasher = state.build_hasher();
        hasher.write_u8(salt);
        hasher.finish()
    };
    TrimmedNonEmptyString(format!("{:016x}{:016x}", part(0), part(1)))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Every event of the current thread, one line each: level, then fields.
    #[derive(Clone, Default)]
    struct Logged(std::sync::Arc<std::sync::Mutex<Vec<String>>>);
    struct Fields(String);
    impl tracing::field::Visit for Fields {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            use std::fmt::Write;
            let _ = write!(self.0, " {}={value:?}", field.name());
        }
    }
    impl tracing::Subscriber for Logged {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let mut fields = Fields(event.metadata().level().to_string());
            event.record(&mut fields);
            self.0.lock().unwrap().push(fields.0);
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// The review's live finding: an authenticated snapshot read that failed to decode a stored
    /// projection logged Serde's text, which quotes the stored value, in the `cause` field.
    #[test]
    fn an_internal_failure_logs_the_kind_of_its_cause_and_never_its_text() {
        const STORED: &str = "benign stored review sentence";
        let logged = Logged::default();
        let _guard = tracing::subscriber::set_default(logged.clone());
        let cause = serde_json::from_value::<bool>(serde_json::json!(STORED)).unwrap_err();
        assert!(cause.to_string().contains(STORED));
        let error = ApiError::internal_because(Internal::InternalError, Some(&cause.loggable()));
        assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
        let lines = logged.0.lock().unwrap().clone();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            !lines[0].contains(STORED),
            "stored text reached the log: {lines:?}"
        );
        assert!(lines[0].contains("JSON data error"), "{lines:?}");
    }

    /// The review's live finding on the production path: `HttpReadError::Internal` carries a
    /// `t3_orchestration::Error`, and coercing it to `&dyn Error` logged `cause="dyn Error"`
    /// for every failure. The cause now arrives redacted, with the error's own classification.
    #[test]
    fn an_orchestration_failure_logs_its_real_cause_class_not_dyn_error() {
        const STORED: &str = "benign stored review sentence";
        let json = serde_json::from_value::<bool>(serde_json::json!(STORED)).unwrap_err();
        let syntax = serde_json::from_str::<Value>("{\n  oops").unwrap_err();
        let io = std::io::Error::from(std::io::ErrorKind::NotFound);
        for (cause, expected) in [
            (
                t3_orchestration::error::Error::Json(json),
                "JSON data error",
            ),
            (
                t3_orchestration::error::Error::Json(syntax),
                "JSON syntax error at line 2 column 3",
            ),
            (
                t3_orchestration::error::Error::Io(io),
                "I/O error (entity not found)",
            ),
        ] {
            let logged = Logged::default();
            let _guard = tracing::subscriber::set_default(logged.clone());
            ApiError::internal_because(Internal::InternalError, Some(&cause.loggable()));
            let lines = logged.0.lock().unwrap().clone();
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(lines[0].contains(expected), "{expected}: {lines:?}");
            assert!(!lines[0].contains("dyn Error"), "{lines:?}");
            assert!(!lines[0].contains(STORED), "{lines:?}");
        }
    }

    #[test]
    fn a_pending_connect_device_is_forbidden_not_a_credential_failure() {
        let error = ApiError::from_auth(Error::ConnectApprovalPending, Internal::InternalError);
        assert_eq!(error.status, StatusCode::FORBIDDEN);
        assert!(!error.dpop_failed());
        let body = error.body.unwrap();
        assert_eq!(body["_tag"], "EnvironmentConnectApprovalPendingError");
        assert_eq!(body["code"], "connect_approval_pending");
        assert!(body["traceId"].is_string(), "{body}");
    }
}
