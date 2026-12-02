//! The privacy audit of every log line the running server can write.
//!
//! Log lines reach stderr, files and, when configured, an OTLP exporter, and the telemetry layer
//! only scrubs credential-shaped text. A Serde error quotes the value it rejected, and a stored
//! label, title, prompt or projection value is somebody's text. Until round 4 this test emulated
//! scopes and types over raw tokens to decide whether a log argument was safe, and every round
//! found five more spellings it could not follow. It no longer reads arguments at all. The
//! compiler decides, in three layers, and this test pins the layers:
//!
//! 1. **Values are typed.** The server's crates log through `t3_contracts::log::{warn, ..}`, whose
//!    field values must be `LogSafe`: a sealed trait that a number, a flag, a `&'static str`, a
//!    typed id, a path, a `LoggableError` or a `LogText` implement, and a `String`, a borrowed
//!    `&str`, a `Debug` or an error's `Display` do not. A shadowed parameter, a generic parameter
//!    type, a `Display` impl behind a name collision, a `?` on a `Result`, a nested unary operator:
//!    none of them compiles. (`t3-contracts` has compile-fail doctests for each.)
//! 2. **The raw macros are unreachable.** The server's crates have no `tracing` or `log`
//!    dependency, so rustc refuses `tracing::warn!`, a renamed or re-exported import, a
//!    `cfg_attr(.., instrument)` and a `Span` passed as a parameter. [`manifests`] pins that, and
//!    the one door left open (`t3_contracts::log::__tracing`, which the macros expand through) by
//!    name. A span is handed out wrapped (`LogSpan`, `RequestSpan`), so nothing outside the sink
//!    can `record` on one. [`leaks`] refuses `leak`, which would pass run-time text off as a
//!    `&'static str`.
//! 3. **The doors into `LogSafe` are listed.** `impl LogSafe` exists only in
//!    `t3-contracts/src/log_safe.rs` (the trait is sealed, and this test refuses another impl or
//!    an opened seal), and a run-time `String` becomes a `LogText` only through `LogText::new`
//!    inside a function named in [`LOG_TEXT_DOORS`], with the reason it is safe, and a door that
//!    takes text has its callers counted in [`DOOR_CALLS`].
//!
//! `t3-telemetry` is the sink that installs the layers, so it keeps raw `tracing`; every raw call
//! in it is pinned in [`RAW_SITES`]. Crates the server does not link are listed in [`NOT_LINKED`].
//!
//! What is left to review by eye is listed in the report as residuals, not hidden here: a
//! `LogText::new` door that renders the wrong thing, a `LogTag` impl that lies about a variant,
//! `Path::new(&text).display()` (a path made from text), a `&self` door on a value built from text
//! (`Occupant`), and the pinned `t3-telemetry` sites.

#![allow(clippy::unwrap_used)]

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::ToTokens;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};
use syn::{ExprPath, ImplItemFn, ItemFn, ItemType, Macro, TraitItemFn, UseRename, visit::Visit};

/// The crates under `crates/` whose code the server does not link. Checked against
/// `cargo metadata` by hand when a crate is added: `t3-server`'s dependency closure is every other
/// crate in the directory.
const NOT_LINKED: &[(&str, &str)] = &[
    ("t3-ui", "client UI process; not a dependency of t3-server"),
    ("t3-client", "client runtime; not a dependency of t3-server"),
    (
        "t3-desktop-backend",
        "desktop shell; not a dependency of t3-server",
    ),
    (
        "t3-platform",
        "client platform layer (`log` facade); not a dependency of t3-server",
    ),
    ("t3-i18n", "client strings; not a dependency of t3-server"),
    ("t3-theme", "client themes; not a dependency of t3-server"),
];

/// Crates that keep `tracing` in `[dependencies]`, with why. Everything else in `crates/` that the
/// server links has none.
const RAW_CRATES: &[(&str, &str)] = &[
    (
        "t3-contracts",
        "owns `t3_contracts::log`, whose macros expand to `tracing`'s (`src/log.rs` only)",
    ),
    (
        "t3-telemetry",
        "the sink: installs the layers and exporters, and opens the request and stall spans; \
         every raw call is pinned in `RAW_SITES`",
    ),
];

/// A dependency a linked crate may have although its name looks like logging: nothing it exports
/// can write a line.
const ALLOWED_DEPENDENCIES: &[(&str, &str, &str)] = &[(
    "t3-server",
    "tracing-subscriber",
    "the standalone binary's fmt subscriber (`src/bin/t3.rs`); the crate has no logging macro",
)];

/// Dependency names that can log, or can re-export something that can.
fn is_logging_dependency(name: &str) -> bool {
    name == "log"
        || name.starts_with("tracing")
        || matches!(
            name,
            "slog" | "env_logger" | "fern" | "log4rs" | "flexi_logger" | "simplelog"
        )
}

/// Macro names that write a log line or a span, under any path.
const LOG_MACROS: &[&str] = &[
    "trace",
    "debug",
    "info",
    "warn",
    "error",
    "event",
    "span",
    "log",
    "trace_span",
    "debug_span",
    "info_span",
    "warn_span",
    "error_span",
];

/// Method names that put a value on a span or event after it was created.
const RECORDING_METHODS: &[&str] = &[
    "record",
    "record_all",
    "set_attribute",
    "add_event",
    "instrument",
    "in_current_span",
];

/// Where a run-time `String` may become a `LogText` (`LogText::new`): file, function, number of
/// calls, and why what it renders carries no stored, provider or user text. A new door, or a
/// second call in a listed function, is a review decision made by editing this table.
const LOG_TEXT_DOORS: &[(&str, &str, usize, &str)] = &[
    (
        "t3-cloud/src/lib.rs",
        "loggable",
        1,
        "`Error::loggable`: an exhaustive match of closed phrases, a retry-after count and unit-only `Debug` tags",
    ),
    (
        "t3-config/src/keybindings.rs",
        "default_loggable",
        1,
        "a built-in default keybinding's key or command, merged in by `sync_defaults_inner`, never read from the user's file",
    ),
    (
        "t3-config/src/lib.rs",
        "loggable",
        1,
        "`Error::loggable`: variant, operation name, I/O kind, JSON category and position, never `Invalid` or `ManagedPolicy` detail",
    ),
    (
        "t3-git/src/lib.rs",
        "loggable",
        1,
        "`GitError::loggable`: variant, exit status, classified failure kinds and byte counts, never stderr, argv or paths",
    ),
    (
        "t3-host/src/occupancy.rs",
        "loggable",
        1,
        "`Occupant`'s `Display`: a pid, the kernel's process name and a path it holds, control characters escaped; the operator needs it and the cleanup report shows it too",
    ),
    (
        "t3-host/src/occupancy.rs",
        "printed_loggable",
        1,
        "`printable` text: a kernel process name or a path on this machine's own file system, control characters escaped",
    ),
    (
        "t3-orchestration/src/error.rs",
        "loggable",
        1,
        "`Error::loggable`: an exhaustive match that names the variant and closed facts, never a message (tests: `log_chain`, `ports`)",
    ),
    (
        "t3-orchestration/src/ports/thread_project/pull_request_sync_reactor.rs",
        "key_loggable",
        1,
        "the pull request host, owner and repository the user linked. Not secret, but a private repository's or an internal forge host's name reaches OTLP logs; the TypeScript reactor logs the same `key` field (parity, the coordinator's decision)",
    ),
    (
        "t3-orchestration/src/ports/thread_project/pull_request_watch_reactor.rs",
        "ended_loggable",
        1,
        "ids, a pull request reference and counters (the TypeScript reactor logs the same fields); the reason is a `&'static str`",
    ),
    (
        "t3-orchestration/src/stores/outbox.rs",
        "effect_id_loggable",
        1,
        "the id T3 assigned when it wrote the outbox row; the operator needs it to find a row the worker cannot decode",
    ),
    (
        "t3-persistence/src/error.rs",
        "loggable",
        1,
        "`Error::loggable`: variant, `rusqlite::ErrorCode`, I/O kind, task failure phrase, never SQLite's message",
    ),
    (
        "t3-persistence/src/lib.rs",
        "cause_loggable",
        1,
        "a `String` the database built from `Error::loggable()` or the I/O kind when the fallback happened (`reader_cause`, `checkpoint_cause`)",
    ),
    (
        "t3-preview/src/lib.rs",
        "loggable",
        1,
        "`Error::loggable`: closed variant phrases, URL length only, unit-only reason tags",
    ),
    (
        "t3-project/src/lib.rs",
        "loggable",
        1,
        "`Error::loggable`: variant, JSON position, `&'static str` guard and operation labels, never paths or argv",
    ),
    (
        "t3-provider/src/diagnostics.rs",
        "category_loggable",
        1,
        "the `Display` of a data-less `ServiceError` variant: one of the literals in its `#[error(..)]` attributes",
    ),
    (
        "t3-provider/src/sensitive.rs",
        "loggable",
        1,
        "the `Debug` name of a unit-only `ServiceError` variant",
    ),
    (
        "t3-server/src/adapters/project_setup.rs",
        "terminal_loggable",
        1,
        "the id the terminal manager assigned when it started the setup script",
    ),
    (
        "t3-server/src/adapters/pull_requests.rs",
        "operation_loggable",
        1,
        "a fixed name the pull-request service gives each of its calls, never a value from a request or a row",
    ),
    (
        "t3-server/src/http/error.rs",
        "trace_id_loggable",
        1,
        "32 hex digits this server generated a moment ago (`trace_id`)",
    ),
    (
        "t3-terminal/src/lib.rs",
        "loggable",
        1,
        "`TerminalError::loggable`: operation (`&'static str`), I/O kind, pty pid and grid size, never paths or text",
    ),
];

/// Who may hand a text to a door. A door that takes `&self` renders its own error type, but one
/// that takes text (`*_loggable(text)`) would make anything loggable for whoever calls it, so every
/// mention of such a name outside its definition is counted here: file, name, mentions (calls
/// and imports).
const DOOR_CALLS: &[(&str, &str, usize)] = &[
    ("t3-config/src/keybindings.rs", "default_loggable", 2),
    ("t3-host/src/storage_cleanup.rs", "printed_loggable", 5),
    (
        "t3-orchestration/src/ports/thread_project/pull_request_sync_reactor.rs",
        "key_loggable",
        1,
    ),
    (
        "t3-orchestration/src/ports/thread_project/pull_request_watch_reactor.rs",
        "ended_loggable",
        2,
    ),
    (
        "t3-orchestration/src/runtime/worker.rs",
        "effect_id_loggable",
        2,
    ),
    ("t3-persistence/src/lib.rs", "cause_loggable", 2),
    ("t3-provider/src/diagnostics.rs", "category_loggable", 1),
    (
        "t3-server/src/adapters/project_setup.rs",
        "terminal_loggable",
        1,
    ),
    (
        "t3-server/src/adapters/pull_requests.rs",
        "operation_loggable",
        1,
    ),
    ("t3-server/src/http/error.rs", "trace_id_loggable", 2),
];

/// Every raw `tracing` call left in `t3-telemetry` (and `t3-contracts/src/log.rs`): file, the
/// call's tokens as `tokens_text` prints them, and why it carries no stored or user text.
/// Editing such a call means editing this table.
const RAW_SITES: &[(&str, &str, &str)] = &[
    (
        "t3-contracts/src/log.rs",
        r#"pub use tracing as __tracing"#,
        "the re-export the macros expand through; `raw_tracing` refuses any other file that names `__tracing`",
    ),
    (
        "t3-contracts/src/log.rs",
        r#"crate : : log : : __tracing : : info_span ! ( $ name $ ( , $ field = $ crate : : log : : __value ( $ value ) ) * )"#,
        "the typed `info_span!`: a literal name and `LogSafe` field values",
    ),
    (
        "t3-telemetry/src/desktop.rs",
        r#"instrument ( name = "DesktopTelemetryReceiver.announceServerReady" , skip_all )"#,
        "`skip_all` and no fields",
    ),
    (
        "t3-telemetry/src/logging.rs",
        r#"record ( & mut visitor )"#,
        "the export layer reading an event's fields",
    ),
    (
        "t3-telemetry/src/logging.rs",
        r#"tracing : : warn ! ( message = % warning )"#,
        "a sentence from `resolve_telemetry`: fixed text and an environment variable's name, never its value (test `telemetry_warnings_never_quote_the_environment_values`)",
    ),
    (
        "t3-telemetry/src/logging.rs",
        r#"use tracing_subscriber : : filter : : LevelFilter as L"#,
        "a level type",
    ),
    (
        "t3-telemetry/src/logging.rs",
        r#"use tracing_subscriber : : { Layer , layer : : Context , prelude : : * , registry : : LookupSpan }"#,
        "layer traits; the glob brings no macro",
    ),
    (
        "t3-telemetry/src/observability.rs",
        r#"tracing : : warn ! ( duration_ms = duration , "event loop stalled" )"#,
        "a number T3 computed",
    ),
    (
        "t3-telemetry/src/observability.rs",
        r#"tracing : : warn_span ! ( "server.eventLoop.stall" , delayMaxMs = duration , cpuCount = readings . cpu_count )"#,
        "numbers T3 computed",
    ),
    (
        "t3-telemetry/src/observability.rs",
        r#"tracing : : warn_span ! ( "server.heap.spike" , heapUsedMb = ( self . heap_used_bytes as f64 / MB as f64 ) . round ( ) as u64 , growthMb = ( self . growth_bytes as f64 / MB as f64 ) . round ( ) as u64 , suspects = ? suspects )"#,
        "numbers, and T3 span names with byte counts",
    ),
    (
        "t3-telemetry/src/rpc.rs",
        r#"use tracing : : Instrument"#,
        "the trait that attaches the request span to its future",
    ),
    (
        "t3-telemetry/src/rpc.rs",
        r#"instrument ( span . 0 )"#,
        "attaches the request span below",
    ),
    (
        "t3-telemetry/src/rpc.rs",
        r#"tracing : : info_span ! ( "ws.rpc" , otel . name = % format ! ( "ws.rpc.{method}" ) , "rpc.transport" = "websocket" , "rpc.system" = "effect-rpc" , "rpc.method" = method , "rpc.aggregate" = aggregate ( method ) )"#,
        "`method` is a `&'static str` from the closed, compiled-in set of WebSocket methods",
    ),
];

/// Files in other crates that name `tracing` in a `#[cfg(test)]` module, which reads the lines
/// the code logs through the crate's `tracing` dev-dependency. Non-test code cannot name it: the
/// crate has no such dependency outside tests.
const TEST_TRACING_FILES: &[(&str, &str)] = &[
    (
        "t3-server/src/adapters/guest/tests/uploads.rs",
        "`#[cfg(test)] mod tests` in `guest.rs`: a subscriber that proves no guest upload reaches a log line",
    ),
    (
        "t3-server/src/http/error.rs",
        "`#[cfg(test)] mod tests`: a subscriber that captures the 500 line",
    ),
];

/// Files in a [`RAW_CRATES`] crate that may name `tracing` at all. A file that names it and is
/// not listed is refused, so a new `tracing` use is a new line here.
const RAW_FILES: &[(&str, &str)] = &[
    (
        "t3-contracts/src/log.rs",
        "the macros: `$crate::log::__tracing::{warn, info_span, ..}` with `LogSafe` field values",
    ),
    (
        "t3-telemetry/src/desktop.rs",
        "`#[instrument(skip_all)]` on an announcement with no fields",
    ),
    (
        "t3-telemetry/src/logging.rs",
        "the layer that exports events: it reads field values, it does not choose them",
    ),
    (
        "t3-telemetry/src/observability.rs",
        "the stall and heap monitors' spans and event (numbers and T3 span names)",
    ),
    ("t3-telemetry/src/otlp.rs", "exporter setup (types only)"),
    (
        "t3-telemetry/src/rpc.rs",
        "the request span: a WebSocket method name from a closed, compiled-in set",
    ),
];

// ---- reading sources ----------------------------------------------------------------------

struct Source {
    /// `crate/src/file.rs`, relative to `crates/`.
    path: String,
    text: String,
}

struct Krate {
    name: String,
    manifest: String,
    sources: Vec<Source>,
}

fn crates_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

fn real_crates() -> Vec<Krate> {
    let root = crates_root();
    let mut names: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .flatten()
        .filter(|e| e.path().join("Cargo.toml").is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let dir = root.join(&name);
            let mut files = Vec::new();
            rust_files(&dir.join("src"), &mut files);
            Krate {
                manifest: std::fs::read_to_string(dir.join("Cargo.toml")).unwrap(),
                sources: files
                    .into_iter()
                    .map(|file| Source {
                        path: format!(
                            "{name}/{}",
                            file.strip_prefix(&dir).unwrap().to_string_lossy()
                        ),
                        text: std::fs::read_to_string(&file).unwrap(),
                    })
                    .collect(),
                name,
            }
        })
        .collect()
}

fn linked(krate: &Krate) -> bool {
    !NOT_LINKED.iter().any(|(name, _)| *name == krate.name)
}

fn is_raw_crate(krate: &Krate) -> bool {
    RAW_CRATES.iter().any(|(name, _)| *name == krate.name)
}

fn parse(source: &Source) -> syn::File {
    syn::parse_file(&source.text)
        .unwrap_or_else(|error| panic!("{} does not parse: {error}", source.path))
}

// ---- token helpers ------------------------------------------------------------------------

/// A token stream flattened, with each group's delimiters kept as `(`/`)`-style markers.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Tok {
    Ident(String),
    Punct(char),
    Lit(String),
    Open(char),
    Close(char),
}

fn flatten(stream: TokenStream, out: &mut Vec<Tok>) {
    for tree in stream {
        match tree {
            TokenTree::Ident(ident) => out.push(Tok::Ident(ident.to_string())),
            TokenTree::Punct(punct) => out.push(Tok::Punct(punct.as_char())),
            TokenTree::Literal(literal) => out.push(Tok::Lit(literal.to_string())),
            TokenTree::Group(group) => {
                let (open, close) = match group.delimiter() {
                    Delimiter::Parenthesis => ('(', ')'),
                    Delimiter::Brace => ('{', '}'),
                    Delimiter::Bracket => ('[', ']'),
                    Delimiter::None => (' ', ' '),
                };
                if group.delimiter() != Delimiter::None {
                    out.push(Tok::Open(open));
                }
                flatten(group.stream(), out);
                if group.delimiter() != Delimiter::None {
                    out.push(Tok::Close(close));
                }
            }
        }
    }
}

fn tokens_of(stream: TokenStream) -> Vec<Tok> {
    let mut out = Vec::new();
    flatten(stream, &mut out);
    out
}

fn is(token: Option<&Tok>, ident: &str) -> bool {
    matches!(token, Some(Tok::Ident(found)) if found == ident)
}

fn punct(token: Option<&Tok>, ch: char) -> bool {
    matches!(token, Some(Tok::Punct(found)) if *found == ch)
}

/// The tokens printed with one space between tokens: stable under reformatting.
fn text(tokens: &[Tok]) -> String {
    let mut out = String::new();
    for token in tokens {
        if !out.is_empty() {
            out.push(' ');
        }
        match token {
            Tok::Ident(s) | Tok::Lit(s) => out.push_str(s),
            Tok::Punct(c) | Tok::Open(c) | Tok::Close(c) => out.push(*c),
        }
    }
    out
}

/// The index just past the group that opens at `open`.
fn group_end(tokens: &[Tok], open: usize) -> usize {
    let mut depth = 0usize;
    for (offset, token) in tokens[open..].iter().enumerate() {
        match token {
            Tok::Open(_) => depth += 1,
            Tok::Close(_) => {
                depth -= 1;
                if depth == 0 {
                    return open + offset + 1;
                }
            }
            _ => {}
        }
    }
    tokens.len()
}

// ---- the findings -------------------------------------------------------------------------

/// What a table header lists dependencies for at run time: `None` for a table that does not
/// (`[dev-dependencies]`, `[package]`), `Some(None)` for a list of them, and `Some(Some(name))`
/// for one dependency's own table (`[dependencies.name]`). Covers `[target.'..'.dependencies]`
/// and `[workspace.dependencies]`.
fn runtime_table(section: &str) -> Option<Option<&str>> {
    for marker in ["dependencies", "build-dependencies"] {
        if section == marker || section.ends_with(&format!(".{marker}")) {
            return Some(None);
        }
        if let Some((before, name)) = section.rsplit_once(&format!("{marker}."))
            && (before.is_empty() || before.ends_with('.'))
        {
            return Some(Some(name.trim_matches('"')));
        }
    }
    None
}

/// The logging crates `manifest` depends on at run time, as `(name, table)`; a dependency renamed
/// with `package = ".."` is read through.
fn logging_dependencies(manifest: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut section = "";
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            section = line.trim_matches(|c| c == '[' || c == ']');
            if let Some(Some(name)) = runtime_table(section)
                && is_logging_dependency(name)
            {
                found.push((name.to_owned(), section.to_owned()));
            }
            continue;
        }
        let Some(table) = runtime_table(section) else {
            continue;
        };
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // In a dependency's own table the keys are `version`, `features`, `package`.
        let key = line.split('=').next().unwrap_or("").trim();
        let key = key.split('.').next().unwrap_or(key).trim_matches('"');
        let key = if table.is_none() { key } else { "" };
        let package = line
            .split("package")
            .nth(1)
            .and_then(|rest| rest.split('"').nth(1))
            .unwrap_or("");
        for name in [key, package] {
            if is_logging_dependency(name) {
                found.push((name.to_owned(), section.to_owned()));
            }
        }
    }
    found
}

/// Layer 2: no linked crate outside [`RAW_CRATES`] depends on a logging crate.
fn manifests(krates: &[Krate]) -> Vec<String> {
    let mut found = Vec::new();
    for krate in krates.iter().filter(|k| linked(k) && !is_raw_crate(k)) {
        for (name, section) in logging_dependencies(&krate.manifest) {
            if ALLOWED_DEPENDENCIES
                .iter()
                .any(|(krate_name, dep, _)| *krate_name == krate.name && *dep == name)
            {
                continue;
            }
            found.push(format!(
                "{}: `{name}` in [{section}]: a crate the server links logs through t3_contracts::log, not `{name}`",
                krate.name
            ));
        }
    }
    found
}

/// The workspace table every crate's `x.workspace = true` reads: no logging crate in it.
fn workspace_manifest(manifest: &str) -> Vec<String> {
    logging_dependencies(manifest)
        .into_iter()
        .map(|(name, section)| {
            format!("workspace Cargo.toml: `{name}` in [{section}] would reach a crate as `.workspace = true`")
        })
        .collect()
}

/// The identifiers a file's tokens use, to find a path that must not appear.
fn idents(source: &Source) -> BTreeSet<String> {
    tokens_of(parse(source).to_token_stream())
        .into_iter()
        .filter_map(|token| match token {
            Tok::Ident(ident) => Some(ident),
            _ => None,
        })
        .collect()
}

/// Layer 2, the door left open: `t3_contracts::log::__tracing` is `pub` because the macros expand
/// through it in the caller's crate. Nothing else may name it, and `tracing` itself may be named
/// only in the pinned files of a [`RAW_CRATES`] crate.
fn raw_tracing(krates: &[Krate]) -> Vec<String> {
    let mut found = Vec::new();
    for krate in krates {
        for source in &krate.sources {
            let used = idents(source);
            if used.contains("__tracing") && source.path != "t3-contracts/src/log.rs" {
                found.push(format!(
                    "{}: names `__tracing`, the raw `tracing` behind t3_contracts::log",
                    source.path
                ));
            }
            if !linked(krate) {
                continue;
            }
            let names_tracing = used.iter().any(|ident| {
                matches!(
                    ident.as_str(),
                    "tracing" | "tracing_core" | "tracing_attributes" | "tracing_log"
                )
            });
            let listed = RAW_FILES.iter().any(|(file, _)| *file == source.path)
                || TEST_TRACING_FILES
                    .iter()
                    .any(|(file, _)| *file == source.path);
            if names_tracing && !listed {
                found.push(format!(
                    "{}: names `tracing`; list the file in RAW_FILES with the reason, or log through t3_contracts::log",
                    source.path
                ));
            }
            if RAW_FILES.iter().any(|(file, _)| *file == source.path) && !is_raw_crate(krate) {
                found.push(format!(
                    "{}: RAW_FILES lists a file outside RAW_CRATES",
                    source.path
                ));
            }
        }
    }
    found
}

/// Layer 3: `LogSafe` and its seal are implemented and named only by `log_safe.rs`.
fn seal(krates: &[Krate]) -> Vec<String> {
    let mut found = Vec::new();
    for krate in krates {
        for source in &krate.sources {
            let tokens = tokens_of(parse(source).to_token_stream());
            if source.path == "t3-contracts/src/log_safe.rs" {
                for (at, token) in tokens.iter().enumerate() {
                    if is(Some(token), "mod") && is(tokens.get(at + 1), "sealed") {
                        let before = &tokens[..at];
                        let public = is(before.last(), "pub")
                            || matches!(before.last(), Some(Tok::Close(')')))
                                && before.iter().rev().take(4).any(|t| is(Some(t), "pub"));
                        if public {
                            found.push(format!(
                                "{}: `mod sealed` is public: the seal is open",
                                source.path
                            ));
                        }
                    }
                    if is(Some(token), "use") {
                        let end = tokens[at..]
                            .iter()
                            .position(|t| punct(Some(t), ';'))
                            .map_or(tokens.len(), |n| at + n);
                        let item = &tokens[at..end];
                        if is(before_use(&tokens, at), "pub")
                            && item
                                .iter()
                                .any(|t| is(Some(t), "Sealed") || is(Some(t), "sealed"))
                        {
                            found.push(format!(
                                "{}: re-exports `Sealed`: the seal is open",
                                source.path
                            ));
                        }
                    }
                }
                continue;
            }
            for (at, token) in tokens.iter().enumerate() {
                if is(Some(token), "LogSafe") && is(tokens.get(at + 1), "for") {
                    found.push(format!(
                        "{}: `impl LogSafe for ..`: only t3-contracts/src/log_safe.rs may implement it",
                        source.path
                    ));
                }
            }
        }
    }
    found
}

fn before_use(tokens: &[Tok], at: usize) -> Option<&Tok> {
    // `pub use` or `pub(crate) use`.
    match at.checked_sub(1).and_then(|i| tokens.get(i)) {
        Some(Tok::Close(')')) => tokens[..at]
            .iter()
            .rev()
            .find(|t| is(Some(t), "pub") || matches!(t, Tok::Open('(')))
            .filter(|t| is(Some(t), "pub")),
        other => other,
    }
}

/// Layer 1's premise: a `&'static str` holds no run-time text. `String::leak`, `Box::leak` and
/// `Vec::leak` make one that does, so a linked crate may not call any of them outside `tests/`.
fn leaks(krates: &[Krate]) -> Vec<String> {
    let mut found = Vec::new();
    for krate in krates.iter().filter(|k| linked(k)) {
        for source in &krate.sources {
            let tokens = tokens_of(parse(source).to_token_stream());
            for (at, token) in tokens.iter().enumerate() {
                let path_or_method = at
                    .checked_sub(1)
                    .is_some_and(|i| punct(tokens.get(i), '.') || punct(tokens.get(i), ':'));
                if is(Some(token), "leak") && path_or_method {
                    found.push(format!(
                        "{}: `leak` makes a `&'static str` from run-time text, which `LogSafe` trusts",
                        source.path
                    ));
                }
            }
        }
    }
    found
}

/// Layer 3: `LogText::new` calls, by file and innermost function.
#[derive(Default)]
struct Doors {
    functions: Vec<String>,
    calls: BTreeMap<(String, String), usize>,
    aliases: Vec<String>,
}

impl Doors {
    fn current(&self) -> String {
        self.functions
            .last()
            .cloned()
            .unwrap_or_else(|| "<item>".to_owned())
    }
    fn scan(&mut self, tokens: &[Tok]) {
        for at in 0..tokens.len() {
            if is(tokens.get(at), "LogText") {
                // `LogText::new` and `<LogText>::new`.
                let colons = if punct(tokens.get(at + 1), '>') {
                    at + 2
                } else {
                    at + 1
                };
                if punct(tokens.get(colons), ':')
                    && punct(tokens.get(colons + 1), ':')
                    && is(tokens.get(colons + 2), "new")
                {
                    let function = self.current();
                    *self.calls.entry((String::new(), function)).or_default() += 1;
                }
                if is(tokens.get(at + 1), "as") {
                    self.aliases.push("`LogText as ..`".to_owned());
                }
            }
        }
    }
}

impl<'ast> Visit<'ast> for Doors {
    fn visit_item_fn(&mut self, item: &'ast ItemFn) {
        self.functions.push(item.sig.ident.to_string());
        syn::visit::visit_item_fn(self, item);
        self.functions.pop();
    }
    fn visit_impl_item_fn(&mut self, item: &'ast ImplItemFn) {
        self.functions.push(item.sig.ident.to_string());
        syn::visit::visit_impl_item_fn(self, item);
        self.functions.pop();
    }
    fn visit_trait_item_fn(&mut self, item: &'ast TraitItemFn) {
        self.functions.push(item.sig.ident.to_string());
        syn::visit::visit_trait_item_fn(self, item);
        self.functions.pop();
    }
    fn visit_macro(&mut self, mac: &'ast Macro) {
        let tokens = tokens_of(mac.tokens.clone());
        self.scan(&tokens);
        syn::visit::visit_macro(self, mac);
    }
    fn visit_expr_path(&mut self, path: &'ast ExprPath) {
        let tokens = tokens_of(path.to_token_stream());
        self.scan(&tokens);
        syn::visit::visit_expr_path(self, path);
    }
    fn visit_item_type(&mut self, item: &'ast ItemType) {
        let tokens = tokens_of(item.ty.to_token_stream());
        if tokens.iter().any(|t| is(Some(t), "LogText")) {
            self.aliases.push(format!("type alias `{}`", item.ident));
        }
        syn::visit::visit_item_type(self, item);
    }
    fn visit_use_rename(&mut self, rename: &'ast UseRename) {
        if rename.ident == "LogText" {
            self.aliases.push("`use .. LogText as ..`".to_owned());
        }
        syn::visit::visit_use_rename(self, rename);
    }
}

fn log_text_doors(krates: &[Krate], complete: bool) -> Vec<String> {
    let mut found = Vec::new();
    let mut seen: BTreeMap<(String, String), usize> = BTreeMap::new();
    for krate in krates {
        for source in &krate.sources {
            if source.path == "t3-contracts/src/log_safe.rs" {
                continue;
            }
            let mut doors = Doors::default();
            doors.visit_file(&parse(source));
            for alias in doors.aliases {
                found.push(format!(
                    "{}: {alias} hides LogText::new from this audit",
                    source.path
                ));
            }
            for ((_, function), count) in doors.calls {
                seen.insert((source.path.clone(), function), count);
            }
        }
    }
    for ((file, function), count) in &seen {
        match LOG_TEXT_DOORS
            .iter()
            .find(|(door_file, door_fn, _, _)| door_file == file && door_fn == function)
        {
            None => found.push(format!(
                "{file}: `{function}` calls LogText::new ({count}x) and is not in LOG_TEXT_DOORS: a String becomes loggable only there, with the reason it is safe"
            )),
            Some((_, _, expected, _)) if expected != count => found.push(format!(
                "{file}: `{function}` calls LogText::new {count}x, LOG_TEXT_DOORS says {expected}"
            )),
            Some(_) => {}
        }
    }
    for (file, function, _, _) in LOG_TEXT_DOORS.iter().filter(|_| complete) {
        if !seen.contains_key(&(file.to_string(), function.to_string())) {
            found.push(format!(
                "LOG_TEXT_DOORS lists `{function}` in {file}, which no longer calls LogText::new: remove the entry"
            ));
        }
    }
    found
}

/// Layer 3, the callers: every `*_loggable` mention that is not its definition.
fn door_calls(krates: &[Krate], complete: bool) -> Vec<String> {
    let mut found = Vec::new();
    let mut seen: BTreeMap<(String, String), usize> = BTreeMap::new();
    for krate in krates.iter().filter(|k| linked(k)) {
        for source in &krate.sources {
            let tokens = tokens_of(parse(source).to_token_stream());
            for (at, token) in tokens.iter().enumerate() {
                let Tok::Ident(name) = token else { continue };
                if !name.ends_with("_loggable")
                    || at.checked_sub(1).is_some_and(|i| is(tokens.get(i), "fn"))
                {
                    continue;
                }
                if is(tokens.get(at + 1), "as") {
                    found.push(format!(
                        "{}: `{name} as ..` hides a LogText door",
                        source.path
                    ));
                }
                *seen.entry((source.path.clone(), name.clone())).or_default() += 1;
            }
        }
    }
    for ((file, name), count) in &seen {
        let expected = DOOR_CALLS
            .iter()
            .find(|(door_file, door, _)| door_file == file && door == name)
            .map(|(_, _, expected)| *expected);
        if expected != Some(*count) {
            found.push(format!(
                "{file}: `{name}` is mentioned {count}x and DOOR_CALLS says {expected:?}: it makes a text loggable, so each use is reviewed"
            ));
        }
    }
    for (file, name, _) in DOOR_CALLS.iter().filter(|_| complete) {
        if !seen.contains_key(&(file.to_string(), name.to_string())) {
            found.push(format!(
                "DOOR_CALLS lists `{name}` in {file}, which no longer uses it"
            ));
        }
    }
    found
}

/// Layer 2 for the sink: every raw `tracing` call in a pinned file, as the tokens print.
fn raw_calls(source: &Source) -> Vec<String> {
    let file = parse(source);
    let tokens = tokens_of(file.to_token_stream());
    let mut sites = Vec::new();
    for at in 0..tokens.len() {
        let Tok::Ident(name) = &tokens[at] else {
            continue;
        };
        // `tracing :: warn_span ! ( .. )`, `info! ( .. )`; a `macro_rules!` wrapper is found by the
        // call inside it.
        if LOG_MACROS.contains(&name.as_str()) && punct(tokens.get(at + 1), '!') {
            let mut start = at;
            while start >= 3
                && punct(tokens.get(start - 1), ':')
                && punct(tokens.get(start - 2), ':')
                && matches!(tokens.get(start - 3), Some(Tok::Ident(_)))
            {
                start -= 3;
            }
            let open = at + 2;
            let end = if matches!(tokens.get(open), Some(Tok::Open(_))) {
                group_end(&tokens, open)
            } else {
                open
            };
            sites.push(text(&tokens[start..end]));
        }
        // `#[tracing::instrument(..)]`, `.instrument(span)`, `.record(..)`, `.set_attribute(..)`.
        if RECORDING_METHODS.contains(&name.as_str()) {
            let method = punct(tokens.get(at.wrapping_sub(1)), '.');
            let attribute =
                at >= 3 && punct(tokens.get(at - 1), ':') && is(tokens.get(at - 3), "tracing");
            let bare_attribute = at >= 1
                && matches!(tokens.get(at - 1), Some(Tok::Open('[')))
                && name == "instrument";
            if method || attribute || bare_attribute {
                let open = at + 1;
                let end = if matches!(tokens.get(open), Some(Tok::Open(_))) {
                    group_end(&tokens, open)
                } else {
                    open
                };
                sites.push(text(&tokens[at..end]));
            }
        }
        // A `use` that names `tracing` or a logging macro: a rename or a re-export.
        if name == "use" {
            let end = tokens[at..]
                .iter()
                .position(|t| punct(Some(t), ';'))
                .map_or(tokens.len(), |n| at + n);
            let item = &tokens[at..end];
            // `use tracing..`, or `use m::warn as emit` (a two-step rename of a logging macro).
            let mentions = item.iter().enumerate().any(|(i, t)| match t {
                Tok::Ident(ident) => {
                    ident.starts_with("tracing")
                        || (LOG_MACROS.contains(&ident.as_str()) && is(item.get(i + 1), "as"))
                }
                _ => false,
            });
            if mentions {
                let public =
                    at >= 1 && matches!(tokens.get(at - 1), Some(Tok::Ident(p)) if p == "pub");
                sites.push(format!(
                    "{}{}",
                    if public { "pub " } else { "" },
                    text(item)
                ));
            }
        }
    }
    sites
}

fn raw_sites(krates: &[Krate], complete: bool) -> Vec<String> {
    let mut found = Vec::new();
    let mut seen: BTreeMap<(String, String), usize> = BTreeMap::new();
    for krate in krates.iter().filter(|k| linked(k) && is_raw_crate(k)) {
        for source in &krate.sources {
            if !RAW_FILES.iter().any(|(file, _)| *file == source.path) {
                continue;
            }
            for site in raw_calls(source) {
                if site.starts_with("pub use") && krate.name == "t3-telemetry" {
                    found.push(format!(
                        "{}: `{site}` re-exports logging to every crate that depends on this one",
                        source.path
                    ));
                }
                *seen.entry((source.path.clone(), site)).or_default() += 1;
            }
        }
    }
    let pinned: BTreeMap<(String, String), usize> =
        RAW_SITES
            .iter()
            .fold(BTreeMap::new(), |mut map, (file, site, _)| {
                *map.entry((file.to_string(), (*site).to_owned()))
                    .or_default() += 1;
                map
            });
    for ((file, site), count) in &seen {
        if pinned.get(&(file.clone(), site.clone())) != Some(count) {
            found.push(format!(
                "{file}: raw logging site not pinned in RAW_SITES ({count}x): {site}"
            ));
        }
    }
    for (file, site) in pinned.keys().filter(|_| complete) {
        if !seen.contains_key(&(file.clone(), site.clone())) {
            found.push(format!(
                "RAW_SITES lists a site that is gone from {file}: {site}"
            ));
        }
    }
    found
}

/// All findings. `complete` is true for the real tree, where every table entry must still match
/// something; a planted crate holds only the code a case needs.
fn audit(krates: &[Krate], complete: bool) -> Vec<String> {
    let mut found = manifests(krates);
    found.extend(raw_tracing(krates));
    found.extend(seal(krates));
    found.extend(leaks(krates));
    found.extend(log_text_doors(krates, complete));
    found.extend(door_calls(krates, complete));
    found.extend(raw_sites(krates, complete));
    found
}

// ---- the tests ----------------------------------------------------------------------------

#[test]
fn the_server_logs_only_log_safe_values_through_the_typed_macros() {
    let mut found = audit(&real_crates(), true);
    let workspace = std::fs::read_to_string(crates_root().join("../Cargo.toml")).unwrap();
    found.extend(workspace_manifest(&workspace));
    assert!(found.is_empty(), "{}", found.join("\n"));
}

#[test]
fn every_unlinked_crate_and_every_exemption_names_a_real_crate() {
    let krates = real_crates();
    for (name, _) in NOT_LINKED.iter().chain(RAW_CRATES) {
        assert!(krates.iter().any(|k| k.name == *name), "no crate {name}");
    }
    for (file, _) in RAW_FILES {
        assert!(
            krates
                .iter()
                .flat_map(|k| &k.sources)
                .any(|s| s.path == *file),
            "RAW_FILES: no file {file}"
        );
    }
    for (name, dep, _) in ALLOWED_DEPENDENCIES {
        let krate = krates.iter().find(|k| k.name == *name).unwrap();
        assert!(
            krate.manifest.contains(dep),
            "{name} no longer depends on {dep}"
        );
    }
}

#[test]
fn raw_crates_keep_the_logging_dependency_the_others_lost() {
    // The audit would pass vacuously if `tracing` left `t3-contracts`: the macros would not build.
    for name in ["t3-contracts", "t3-telemetry"] {
        let krate = real_crates().into_iter().find(|k| k.name == name).unwrap();
        assert!(krate.manifest.contains("tracing"), "{name}");
    }
}

// ---- seeded violations: each must fail ----------------------------------------------------

fn planted(name: &str, manifest: &str, files: &[(&str, &str)]) -> Vec<Krate> {
    vec![Krate {
        name: name.to_owned(),
        manifest: manifest.to_owned(),
        sources: files
            .iter()
            .map(|(file, text)| Source {
                path: format!("{name}/{file}"),
                text: (*text).to_owned(),
            })
            .collect(),
    }]
}

const CLEAN_MANIFEST: &str = "[package]\nname = \"t3-example\"\n[dependencies]\nserde = \"1\"\n";

fn refused(krates: &[Krate], containing: &str) {
    let found = audit(krates, false);
    assert!(
        found.iter().any(|line| line.contains(containing)),
        "expected a finding containing {containing:?}, got {found:?}"
    );
}

#[test]
fn a_clean_planted_crate_passes() {
    let krates = planted(
        "t3-example",
        CLEAN_MANIFEST,
        &[(
            "src/lib.rs",
            "fn f(n: u64) { t3_contracts::log::warn!(n = n, \"x\"); }",
        )],
    );
    assert_eq!(audit(&krates, false), Vec::<String>::new());
}

#[test]
fn a_logging_dependency_is_refused_however_it_is_spelled() {
    for manifest in [
        "[dependencies]\ntracing = \"0.1\"\n",
        "[dependencies]\nlog = \"0.4\"\n",
        "[dependencies]\nt = { package = \"tracing\", version = \"0.1\" }\n",
        "[dependencies]\ntracing.workspace = true\n",
        "[dependencies.tracing]\nversion = \"0.1\"\n",
        "[target.'cfg(unix)'.dependencies]\ntracing-core = \"0.1\"\n",
        "[build-dependencies]\ntracing = \"0.1\"\n",
        "[dependencies]\ntracing-subscriber = \"0.3\"\n",
        "[dependencies]\nenv_logger = \"0.11\"\n",
        "[target.'cfg(unix)'.dependencies.tracing]\nversion = \"0.1\"\n",
        "[target.'cfg(unix)'.dependencies.t]\npackage = \"tracing\"\n",
    ] {
        let found = audit(&planted("t3-example", manifest, &[]), false);
        assert!(!found.is_empty(), "accepted {manifest:?}");
    }
    // Tests may read what the code logs.
    let found = audit(
        &planted("t3-example", "[dev-dependencies]\ntracing = \"0.1\"\n", &[]),
        false,
    );
    assert!(found.is_empty(), "{found:?}");
}

/// A rename in the workspace table would let a crate write `t.workspace = true`, which names no
/// logging crate.
#[test]
fn a_logging_dependency_in_the_workspace_table_is_refused() {
    for manifest in [
        "[workspace.dependencies]\nt = { package = \"tracing\", version = \"0.1\" }\n",
        "[workspace.dependencies]\ntracing = \"0.1\"\n",
        "[workspace.dependencies.t]\npackage = \"log\"\n",
    ] {
        assert!(
            !workspace_manifest(manifest).is_empty(),
            "accepted {manifest:?}"
        );
    }
    let clean = "[workspace.dependencies]\nserde = \"1\"\n";
    assert!(workspace_manifest(clean).is_empty());
}

#[test]
fn reaching_tracing_through_the_contracts_macro_module_is_refused() {
    refused(
        &planted(
            "t3-example",
            CLEAN_MANIFEST,
            &[(
                "src/lib.rs",
                "fn f(secret: &str) { t3_contracts::log::__tracing::warn!(?secret, \"x\"); }",
            )],
        ),
        "__tracing",
    );
    refused(
        &planted(
            "t3-example",
            CLEAN_MANIFEST,
            &[(
                "src/lib.rs",
                "use t3_contracts::log::__tracing as t;\n#[cfg_attr(all(), t::instrument)] fn f(secret: &str) {}",
            )],
        ),
        "__tracing",
    );
}

#[test]
fn naming_tracing_in_an_unlisted_file_is_refused() {
    refused(
        &planted(
            "t3-telemetry",
            "[dependencies]\ntracing = \"0.1\"\n",
            &[(
                "src/extra.rs",
                "fn f(s: &tracing::Span) { s.record(\"k\", 1); }",
            )],
        ),
        "names `tracing`",
    );
}

#[test]
fn implementing_log_safe_outside_its_module_is_refused() {
    for source in [
        "struct X; impl t3_contracts::log_safe::LogSafe for X { fn fmt_safe(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { Ok(()) } }",
        "use t3_contracts::log_safe::LogSafe; struct X; impl LogSafe for X { }",
        "macro_rules! m { ($t:ty) => { impl LogSafe for $t {} }; }",
    ] {
        let found = audit(
            &planted("t3-example", CLEAN_MANIFEST, &[("src/lib.rs", source)]),
            false,
        );
        assert!(!found.is_empty(), "accepted {source}");
    }
}

#[test]
fn an_open_seal_in_the_log_safe_module_is_refused() {
    for source in [
        "pub mod sealed { pub trait Sealed {} }",
        "pub(crate) mod sealed { pub trait Sealed {} }",
        "mod sealed { pub trait Sealed {} } pub use sealed::Sealed;",
    ] {
        let found = audit(
            &planted(
                "t3-contracts",
                "[dependencies]\ntracing = \"0.1\"\n",
                &[("src/log_safe.rs", source)],
            ),
            false,
        );
        assert!(!found.is_empty(), "accepted {source}");
    }
    let found = audit(
        &planted(
            "t3-contracts",
            "[dependencies]\ntracing = \"0.1\"\n",
            &[("src/log_safe.rs", "mod sealed { pub trait Sealed {} }")],
        ),
        false,
    );
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn a_log_text_made_outside_a_listed_door_is_refused() {
    for source in [
        "fn leak(s: String) -> LogText { LogText::new(s) }",
        "fn leak(s: String) -> t3_contracts::log_safe::LogText { t3_contracts::log_safe::LogText::new(s) }",
        // A listed name in an unlisted file, a closure, a function pointer, a macro argument.
        "fn loggable(s: String) -> LogText { LogText::new(s) }",
        "fn f(v: Vec<String>) { let _ = v.into_iter().map(LogText::new).count(); }",
        "fn f(s: String) { let _ = format!(\"{}\", LogText::new(s)); }",
        "fn f(s: String) { let _ = <LogText>::new(s); }",
        // Hiding the name.
        "use t3_contracts::log_safe::LogText as Safe; fn f(s: String) -> Safe { Safe::new(s) }",
        "type Safe = LogText; fn f(s: String) -> Safe { Safe::new(s) }",
    ] {
        let found = audit(
            &planted("t3-example", CLEAN_MANIFEST, &[("src/lib.rs", source)]),
            false,
        );
        assert!(!found.is_empty(), "accepted {source}");
    }
}

#[test]
fn leaking_run_time_text_into_a_static_str_is_refused() {
    for source in [
        "fn f(s: String) { t3_contracts::log::warn!(v = s.leak(), \"x\"); }",
        "fn f(s: String) -> &'static str { String::leak(s) }",
        "fn f(s: String) -> &'static str { Box::leak(s.into_boxed_str()) }",
        "fn f(v: Vec<u8>) { let _: &'static [u8] = Vec::leak(v); }",
    ] {
        refused(
            &planted("t3-example", CLEAN_MANIFEST, &[("src/lib.rs", source)]),
            "`leak`",
        );
    }
}

#[test]
fn a_door_that_takes_text_may_not_gain_a_caller() {
    for source in [
        // The helper is public: another crate hands it a stored value.
        "fn f(secret: &str) { t3_contracts::log::warn!(v = t3_host::occupancy::printed_loggable(secret), \"x\"); }",
        "fn f(secret: &str) { let v = effect_id_loggable(secret); }",
        "use t3_host::occupancy::printed_loggable as p; fn f(secret: &str) { let v = p(secret); }",
        "fn f(v: Vec<String>) { let _ = v.iter().map(|s| operation_loggable(s)).count(); }",
    ] {
        refused(
            &planted("t3-example", CLEAN_MANIFEST, &[("src/lib.rs", source)]),
            "_loggable",
        );
    }
}

#[test]
fn every_door_is_named_so_that_its_callers_are_counted() {
    for (file, function, _, _) in LOG_TEXT_DOORS {
        assert!(
            *function == "loggable" || function.ends_with("_loggable"),
            "{file}: name the door `{function}` `*_loggable`"
        );
    }
}

#[test]
fn a_raw_logging_call_in_the_sink_must_be_pinned() {
    let manifest = "[dependencies]\ntracing = \"0.1\"\n";
    for source in [
        "fn f(secret: String) { tracing::warn!(%secret, \"x\"); }",
        "use tracing::warn as emit; fn f(secret: String) { emit!(%secret); }",
        "mod m { pub use tracing::warn; } use m::warn as emit;",
        "#[cfg_attr(all(), tracing::instrument)] fn f(secret: &str) {}",
        "fn f(s: &tracing::Span, secret: &str) { s.record(\"leaked\", secret); }",
        "macro_rules! wrap { ($($t:tt)*) => { tracing::warn!($($t)*) }; }",
        "pub use tracing::info;",
    ] {
        let found = audit(
            &planted("t3-telemetry", manifest, &[("src/rpc.rs", source)]),
            false,
        );
        assert!(!found.is_empty(), "accepted {source}");
    }
}
