//! What a log line may say about a project failure: the variant and the wrapped error's own
//! rendering; never a project id, a path or a message.

use t3_project::Error;

const SENTINEL: &str = "SENTINEL-project-4242";

#[test]
fn every_variant_names_its_kind_and_a_wrapped_error_keeps_its_own_classification() {
    let syntax = || serde_json::from_str::<serde_json::Value>("{\n  oops").unwrap_err();
    let io = || std::io::Error::new(std::io::ErrorKind::NotFound, SENTINEL);
    for (error, expected) in [
        (Error::NotFound(SENTINEL.into()), "project not found"),
        (
            Error::Conflict {
                workspace_root: SENTINEL.into(),
                conflicting_project_id: SENTINEL.into(),
            },
            "workspace already belongs to a project",
        ),
        (Error::Invalid(SENTINEL.into()), "invalid project input"),
        (
            Error::Unavailable("git"),
            "required backend is unavailable (git)",
        ),
        (Error::Cancelled, "project operation was cancelled"),
        (
            Error::Operation {
                operation: "clone",
                detail: SENTINEL.into(),
            },
            "clone failed",
        ),
        (
            Error::Json(syntax()),
            "JSON syntax error at line 2 column 3",
        ),
        (
            Error::Git(t3_git::GitError::Io(io())),
            "Git filesystem operation failed: I/O error (entity not found)",
        ),
        (
            Error::Config(t3_config::Error::Json(syntax())),
            "JSON syntax error at line 2 column 3",
        ),
        (
            Error::Orchestration(t3_orchestration::error::Error::Io(io())),
            "I/O error (entity not found)",
        ),
    ] {
        let text = error.loggable().to_string();
        assert_eq!(text, expected);
        assert!(!text.contains(SENTINEL), "{text}");
    }
}
