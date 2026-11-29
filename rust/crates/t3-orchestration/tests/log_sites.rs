//! Log lines reach stderr, files and, when configured, an OTLP exporter, and the telemetry layer
//! only scrubs credential-shaped text. An error's own text can quote stored or user content (a
//! Serde error repeats the value it rejected), so a log call formats an `Error` through
//! `Error::loggable()` and a failed task through `error::task_failure`, never as itself.
use std::path::{Path, PathBuf};

/// Interpolations that put an error's own text, or its debug form, into a log line.
const RAW: &[&str] = &[
    "{error}",
    "{error:",
    "{hook_error",
    "{other",
    "{e}",
    "%error",
    "?error",
    "error.to_string()",
    ".detail",
];

/// Logging sites that format an error this rule does not cover, with the reason.
const EXEMPT: &[(&str, &str)] = &[(
    "composition.rs",
    "`%error` is a Git binding error naming a folder, logged before this rule; it holds no stored text",
)];

fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("source directory") {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            sources(&path, found);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            found.push(path);
        }
    }
}

/// The text between the parentheses of the macro call that starts at `open`, string literals
/// skipped over so a parenthesis inside a message does not end the call early.
fn arguments(text: &str, open: usize) -> &str {
    let bytes = text.as_bytes();
    let (mut depth, mut index) = (0usize, open);
    while index < bytes.len() {
        match bytes[index] {
            b'"' => {
                index += 1;
                while bytes[index] != b'"' {
                    index += if bytes[index] == b'\\' { 2 } else { 1 };
                }
            }
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return &text[open + 1..index];
                }
            }
            _ => {}
        }
        index += 1;
    }
    panic!("unbalanced macro call");
}

#[test]
fn no_log_call_formats_an_error_as_itself() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    sources(&root, &mut files);
    let (mut calls, mut offenders) = (0, Vec::new());
    for file in files {
        let name = file
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        if EXEMPT.iter().any(|(exempt, _)| *exempt == name) {
            continue;
        }
        let text = std::fs::read_to_string(&file).unwrap();
        for level in ["warn", "error", "info", "debug", "trace"] {
            let call = format!("tracing::{level}!(");
            for (at, _) in text.match_indices(&call) {
                calls += 1;
                let args = arguments(&text, at + call.len() - 1);
                if let Some(raw) = RAW.iter().find(|raw| args.contains(**raw)) {
                    let line = text[..at].matches('\n').count() + 1;
                    offenders.push(format!("{name}:{line} formats `{raw}`"));
                }
            }
        }
    }
    assert!(calls >= 40, "the scan found only {calls} log calls");
    assert!(
        offenders.is_empty(),
        "format an Error with `.loggable()` and a JoinError with `error::task_failure`:\n{}",
        offenders.join("\n")
    );
}
