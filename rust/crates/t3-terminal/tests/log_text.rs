//! What a log line may say about a terminal failure: the variant, the static operation name, the
//! I/O kind and the PTY's numbers.

use t3_terminal::TerminalError;

const SENTINEL: &str = "SENTINEL-folder-4242";

/// The review's catalogue: `Pty` lost its `operation` ("spawn", "resize", "write") and the I/O
/// errors their kind.
#[test]
fn every_variant_names_its_operation_and_kind_and_none_quotes_a_path_or_message() {
    let io = || std::io::Error::new(std::io::ErrorKind::PermissionDenied, SENTINEL);
    for (error, expected) in [
        (
            TerminalError::CwdNotFound {
                cwd: SENTINEL.into(),
            },
            "terminal folder does not exist",
        ),
        (
            TerminalError::CwdNotDirectory {
                cwd: SENTINEL.into(),
            },
            "terminal folder is not a directory",
        ),
        (
            TerminalError::CwdStat {
                cwd: SENTINEL.into(),
                source: io(),
            },
            "could not access the terminal folder: I/O error (permission denied)",
        ),
        (
            TerminalError::SessionLookup {
                thread_id: SENTINEL.into(),
                terminal_id: SENTINEL.into(),
            },
            "unknown terminal session",
        ),
        (
            TerminalError::NotRunning {
                thread_id: SENTINEL.into(),
                terminal_id: SENTINEL.into(),
            },
            "terminal is not running",
        ),
        (
            TerminalError::ProviderInstanceNotFound(SENTINEL.into()),
            "provider instance is not available",
        ),
        (
            TerminalError::ProviderEnvironment(SENTINEL.into(), SENTINEL.into()),
            "could not prepare the provider environment",
        ),
        (
            TerminalError::History {
                operation: "persist",
                thread_id: SENTINEL.into(),
                terminal_id: SENTINEL.into(),
                source: io(),
            },
            "terminal history persist failed: I/O error (permission denied)",
        ),
        (
            TerminalError::Pty {
                operation: "resize",
                message: SENTINEL.into(),
                pid: Some(42),
                cols: Some(80),
                rows: Some(24),
                missing: false,
            },
            "PTY resize failed (missing: false, pid: Some(42), grid: Some(80)xSome(24))",
        ),
        (
            TerminalError::InvalidInput(SENTINEL.into()),
            "invalid terminal input",
        ),
        (TerminalError::Stopped, "terminal manager has stopped"),
        (
            TerminalError::Worker(SENTINEL.into()),
            "terminal worker failed",
        ),
    ] {
        let text = error.loggable().to_string();
        assert_eq!(text, expected);
        assert!(!text.contains(SENTINEL), "{text}");
    }
}
