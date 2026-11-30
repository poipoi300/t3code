//! What a log line may say about a T3 Connect failure: the variant and its closed reason.

use t3_cloud::{Error, Rejection, guest::GuestFailure, managed::EndpointStatus};
use t3_contracts::{
    orchestrator_mcp::OrchestratorMcpFailureCode, relay::RelayManagedEndpointProviderKind,
};

const SENTINEL: &str = "SENTINEL-connector-text-4242";

/// The review's catalogue: all 17 variants collapsed to `t3_cloud::Error`, so an operator could
/// not tell a replayed proof from an expired credential or a missing login.
#[test]
fn every_variant_keeps_its_own_closed_classification() {
    for (error, expected) in [
        (
            Error::Remote {
                rejection: Rejection::Forbidden,
                retry_after_ms: Some(1500),
            },
            "remote request failed (Forbidden, retry after 1500 ms)",
        ),
        (
            Error::Remote {
                rejection: Rejection::Unavailable,
                retry_after_ms: None,
            },
            "remote request failed (Unavailable)",
        ),
        (
            Error::EndpointUnavailable {
                status: EndpointStatus::Failed {
                    provider_kind: RelayManagedEndpointProviderKind::Manual,
                    failure: SENTINEL.into(),
                    reason: SENTINEL.into(),
                },
            },
            "managed endpoint is unavailable (failed)",
        ),
        (
            Error::EndpointUnavailable {
                status: EndpointStatus::Disabled,
            },
            "managed endpoint is unavailable (disabled)",
        ),
        (Error::Configuration, "invalid remote configuration"),
        (Error::Proof, "remote proof rejected"),
        (Error::Replay, "remote proof replayed"),
        (Error::Storage, "secret storage operation failed"),
        (Error::Protocol, "remote response has an invalid shape"),
        (
            Error::PeerFailure {
                code: OrchestratorMcpFailureCode::CapabilityDenied,
            },
            "remote MCP call refused (CapabilityDenied)",
        ),
        (Error::NotLinked, "environment is not linked"),
        (Error::Superseded, "remote operation was superseded"),
        (Error::Disabled, "remote operation is disabled"),
        (
            Error::Identity,
            "remote identity or capabilities do not match",
        ),
        (Error::Expired, "remote credential expired"),
        (Error::LoginRequired, "cloud authorization must be renewed"),
        (
            Error::Guest(GuestFailure::Used),
            "guest access rejected (Used)",
        ),
        (Error::Process, "owned connector process failed"),
        (Error::Io, "connection I/O failed"),
    ] {
        let text = error.loggable().to_string();
        assert_eq!(text, expected);
        assert!(!text.contains(SENTINEL), "{text}");
    }
}
