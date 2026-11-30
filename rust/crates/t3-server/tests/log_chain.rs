//! Every error enum that wraps a JSON or I/O failure keeps it in its `source()` chain, so
//! `loggable()` can say which failure it was (kind, category and position) without quoting it.
//!
//! `#[error(transparent)]` makes `source()` the payload's `source()`, which skips a leaf payload:
//! `t3_config::Error::Json` used to log as `t3_config::Error` and every HTTP 500 as `dyn Error`.
//! These are the real types the review named; each is reached through a `&dyn Error`, the way a
//! generic log site or `ApiError::internal_because` sees it.

#![allow(clippy::unwrap_used)]

use std::error::Error;
use t3_contracts::log_safe::LogError as _;

const STORED: &str = "a harmless example sentence";

fn json() -> serde_json::Error {
    serde_json::from_str::<serde_json::Value>("{\n  oops").unwrap_err()
}
fn data() -> serde_json::Error {
    serde_json::from_value::<bool>(serde_json::json!(STORED)).unwrap_err()
}
fn io() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::NotFound, STORED)
}

const SYNTAX: &str = "JSON syntax error at line 2 column 3";
const DATA: &str = "JSON data error";
const NOT_FOUND: &str = "I/O error (entity not found)";

fn rendered(error: &(dyn Error + 'static)) -> String {
    error.loggable().to_string()
}

#[test]
fn a_json_or_io_payload_survives_every_domain_wrapper() {
    assert!(data().to_string().contains(STORED), "the premise");
    let cases: Vec<(&str, Box<dyn Error + Send + Sync>, &str)> = vec![
        (
            "config json",
            Box::new(t3_config::Error::from(json())),
            SYNTAX,
        ),
        (
            "config data",
            Box::new(t3_config::Error::from(data())),
            DATA,
        ),
        (
            "config persistence io",
            Box::new(t3_config::Error::from(t3_persistence::Error::from(io()))),
            NOT_FOUND,
        ),
        ("auth json", Box::new(t3_auth::Error::from(json())), SYNTAX),
        (
            "auth persistence io",
            Box::new(t3_auth::Error::from(t3_persistence::Error::from(io()))),
            NOT_FOUND,
        ),
        (
            "persistence io",
            Box::new(t3_persistence::Error::from(io())),
            NOT_FOUND,
        ),
        (
            "orchestration json",
            Box::new(t3_orchestration::error::Error::from(json())),
            SYNTAX,
        ),
        (
            "orchestration io",
            Box::new(t3_orchestration::error::Error::from(io())),
            NOT_FOUND,
        ),
        (
            "orchestration persistence io",
            Box::new(t3_orchestration::error::Error::from(
                t3_persistence::Error::from(io()),
            )),
            NOT_FOUND,
        ),
        (
            "project json",
            Box::new(t3_project::Error::from(json())),
            SYNTAX,
        ),
        (
            "project config json",
            Box::new(t3_project::Error::from(t3_config::Error::from(json()))),
            SYNTAX,
        ),
        (
            "project orchestration io",
            Box::new(t3_project::Error::from(
                t3_orchestration::error::Error::from(io()),
            )),
            NOT_FOUND,
        ),
        (
            "scheduler json",
            Box::new(t3_scheduler::Error::from(json())),
            SYNTAX,
        ),
        ("usage io", Box::new(t3_usage::Error::from(io())), NOT_FOUND),
        (
            "usage json",
            Box::new(t3_usage::Error::from(json())),
            SYNTAX,
        ),
        (
            "shared json",
            Box::new(t3_shared::Error::from(json())),
            SYNTAX,
        ),
        (
            "server io",
            Box::new(t3_server::Error::from(io())),
            NOT_FOUND,
        ),
        (
            "cli io",
            Box::new(t3_server::cli::CliError::from(io())),
            NOT_FOUND,
        ),
    ];
    let mut failures = Vec::new();
    for (name, error, expected) in cases {
        let text = rendered(&*error);
        if !text.ends_with(expected) || text.contains(STORED) {
            failures.push(format!("{name}: `{text}` should end with `{expected}`"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn a_boxed_error_keeps_its_classification_whichever_way_it_is_boxed() {
    let boxed_leaf = Box::new(json());
    assert!(rendered(&*boxed_leaf).ends_with(SYNTAX));
    let boxed_domain: Box<dyn Error + Send + Sync> = Box::new(t3_config::Error::from(json()));
    assert!(rendered(&*boxed_domain).ends_with(SYNTAX));
    let sized_domain = Box::new(t3_config::Error::from(t3_persistence::Error::from(io())));
    assert!(rendered(&*sized_domain).ends_with(NOT_FOUND));
}
