//! What a log line may say about a Git failure: the variant, the exit status, the classified
//! failure kind or reason, byte counts and fixed reasons; never stderr, arguments, paths or text.

use crate::{CommandError, GitError, VcsFailure};
use std::path::Path;
use t3_process::{ProcessError, ProcessOutput};

const SENTINEL: &str = "SENTINEL-ref-or-remote-4242";

fn output(stderr: &str) -> ProcessOutput {
    ProcessOutput {
        stdout: Vec::new(),
        stderr: stderr.as_bytes().to_vec(),
        code: Some(128),
        timed_out: false,
        stdout_truncated: false,
        stderr_truncated: false,
        stdout_invalid_utf8: false,
        stderr_invalid_utf8: false,
    }
}

/// The review's catalogue: a missing `git` binary, a timeout, an exit code and a classified
/// failure all logged as `t3_git::GitError`.
#[test]
fn every_variant_names_its_status_or_kind_and_none_quotes_stderr_or_a_path() {
    let io = || std::io::Error::new(std::io::ErrorKind::NotFound, SENTINEL);
    let vcs = VcsFailure::exit(
        "Git.test",
        Path::new("/home/someone/secret-repo"),
        3,
        &output(&format!("fatal: Authentication failed for '{SENTINEL}'")),
        None,
        None,
    );
    let command = CommandError {
        operation: "Git.fetch".into(),
        command: "git".into(),
        cwd: SENTINEL.into(),
        argument_count: 4,
        exit_code: Some(128),
        reason: Some(t3_contracts::git::GitCommandFailureReason::RemoteUnreachable),
        detail: SENTINEL.into(),
        stdout_length: 0,
        stderr_length: 57,
    };
    for (error, expected) in [
        (
            GitError::from(vcs),
            "Git VCS failure (exit, Authentication)",
        ),
        (
            GitError::from(command),
            "Git command failed (exit Some(128), reason Some(RemoteUnreachable), 4 argument(s), 0 stdout and 57 stderr byte(s))",
        ),
        (
            GitError::Process(ProcessError::NotFound {
                program: SENTINEL.into(),
            }),
            "Git executable not found",
        ),
        (
            GitError::Process(ProcessError::Timeout {
                timeout: std::time::Duration::from_secs(30),
            }),
            "Git timed out after 30000 ms",
        ),
        (
            GitError::Process(ProcessError::Spawn {
                program: SENTINEL.into(),
                source: io(),
            }),
            "Git could not be started: I/O error (entity not found)",
        ),
        (
            GitError::Process(ProcessError::Cancelled),
            "Git was cancelled",
        ),
        (
            GitError::Exit {
                code: Some(1),
                stderr: SENTINEL.into(),
            },
            "Git exited with Some(1) (27 stderr byte(s))",
        ),
        (
            GitError::Io(io()),
            "Git filesystem operation failed: I/O error (entity not found)",
        ),
        (
            GitError::InvalidOutput(SENTINEL.into()),
            "invalid Git output",
        ),
        (
            GitError::RepositoryChanged {
                path: SENTINEL.into(),
                detail: "the git directory was replaced",
            },
            "repository identity changed (the git directory was replaced)",
        ),
        (
            GitError::LaunchRefused("Folder was replaced since check"),
            "Git was not launched (Folder was replaced since check)",
        ),
        (
            GitError::InvalidArgument(SENTINEL.into()),
            "invalid Git argument",
        ),
    ] {
        let text = error.loggable().to_string();
        assert_eq!(text, expected);
        assert!(!text.contains(SENTINEL), "{text}");
    }
}
