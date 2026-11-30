//! What a log line may say about a preview error: the variant and its closed reasons.

use t3_contracts::{
    preview::PreviewStopLocalServerReason, preview_automation::PreviewAutomationControlReason,
};
use t3_preview::Error;

const SENTINEL: &str = "SENTINEL-page-text-4242";

/// The review's live finding: the worker's start-up failure logged
/// `{"error":"t3_preview::Error"}`, hiding Node.js missing from a timeout from a disconnect.
#[test]
fn every_variant_names_what_failed_and_none_quotes_a_page_or_url() {
    for (error, expected) in [
        (
            Error::Mcp(t3_mcp::McpError::Failure {
                code: SENTINEL.into(),
                message: SENTINEL.into(),
            }),
            "MCP error",
        ),
        (
            Error::InvalidUrl {
                reason: SENTINEL.into(),
                input_length: 12,
                protocol: Some(SENTINEL.into()),
            },
            "invalid preview URL (12 characters)",
        ),
        (
            Error::NodeRequired,
            "Node.js and playwright-core are required",
        ),
        (Error::TabNotFound, "preview tab not found"),
        (Error::ControlRequired, "server control required"),
        (
            Error::Control(PreviewAutomationControlReason::HumanControl),
            "browser control changed (HumanControl)",
        ),
        (
            Error::operation(SENTINEL, SENTINEL),
            "preview operation failed",
        ),
        (
            Error::Timeout(SENTINEL.into()),
            "preview operation timed out",
        ),
        (Error::Disconnected, "browser driver disconnected"),
        (Error::Io(SENTINEL.into()), "browser driver I/O failed"),
        (
            Error::InvalidInput(SENTINEL.into()),
            "invalid preview input",
        ),
        (
            Error::Stop(PreviewStopLocalServerReason::NotFound),
            "could not stop local server (NotFound)",
        ),
    ] {
        let text = error.loggable().to_string();
        assert_eq!(text, expected);
        assert!(!text.contains(SENTINEL), "{text}");
    }
}
