//! The privacy audit of every log line the running server can write.
//!
//! Log lines reach stderr, files and, when configured, an OTLP exporter, and the telemetry layer
//! only scrubs credential-shaped text. What a log call formats must therefore be known to be safe:
//! a Serde error quotes the value it rejected, and a stored label, title, prompt or projection
//! value is somebody's text. This test reads the *tokens* of every `.rs` file under `src` in the
//! crates the server links (so an imported macro, a macro inside `select!`, a positional argument
//! and an inline `{name}` capture are all found, however they are spelled), parses each logging
//! call's arguments, and fails on any argument that is not
//!
//! - a literal,
//! - a call to one of the sanctioned renderers (`.loggable()`, `task_failure`, `path_tag`,
//!   `error_kind`, `type_name`), a counter-like method (`len`, `count`, `kind`, `code` ...), or
//! - listed in `AUDITED` with the file, the exact expression and why it is safe.
//!
//! Adding a log argument therefore means either using a renderer or writing down, in review, what
//! the value is. Crates the server does not link are listed in `NOT_LINKED` with the reason.

#![allow(clippy::unwrap_used)]

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    str::FromStr,
};
use syn::{
    Expr, Ident, Token,
    parse::{ParseStream, Parser},
    punctuated::Punctuated,
};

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

const LEVELS: &[&str] = &[
    "trace",
    "debug",
    "info",
    "warn",
    "error",
    "event",
    "span",
    "trace_span",
    "debug_span",
    "info_span",
    "warn_span",
    "error_span",
];

/// Methods whose result is a number, a flag or a fixed vocabulary, whatever the receiver.
const SAFE_METHODS: &[&str] = &[
    "loggable",
    "kind",
    "code",
    "len",
    "count",
    "is_empty",
    "is_some",
    "is_none",
    "is_ok",
    "is_err",
    "elapsed_ms",
    "as_millis",
    "as_secs",
    "as_secs_f64",
];

/// Functions that return a fixed vocabulary or a redacted rendering.
const SAFE_FUNCTIONS: &[&str] = &["task_failure", "path_tag", "error_kind", "type_name"];

/// Argument expressions that are safe, by file and exact text (whitespace removed), with the
/// reason. The reason names what the value is: an id T3 assigned, a number, a fixed vocabulary, a
/// message T3 wrote, or a path of a file T3 itself keeps.
const AUDITED: &[(&str, &str, &str)] = &[
    (
        r#"t3-config/src/keybindings.rs"#,
        r#"default.command.0"#,
        r#"a built-in default keybinding"#,
    ),
    (
        r#"t3-config/src/keybindings.rs"#,
        r#"default.key.0"#,
        r#"a built-in default keybinding"#,
    ),
    (
        r#"t3-config/src/keybindings.rs"#,
        r#"MAX_KEYBINDINGS_COUNT"#,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-config/src/runtime.rs"#,
        r#"lock_path.display()"#,
        r#"a path on this machine's own file system; the operator needs it and the cleanup report shows it too"#,
    ),
    (
        r#"t3-config/src/runtime.rs"#,
        r#"path.display()"#,
        r#"a path on this machine's own file system; the operator needs it and the cleanup report shows it too"#,
    ),
    (
        r#"t3-device/src/agent.rs"#,
        r#"launcher"#,
        r#"the name of a launcher script T3 wrote"#,
    ),
    (
        r#"t3-host/src/storage_cleanup.rs"#,
        r#"checkout.display()"#,
        r#"a path on this machine's own file system; the operator needs it and the cleanup report shows it too"#,
    ),
    (
        r#"t3-host/src/storage_cleanup.rs"#,
        r#"limit"#,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-host/src/storage_cleanup.rs"#,
        r#"occupant"#,
        r#"the kernel's process name and a path it holds, control characters removed"#,
    ),
    (
        r#"t3-host/src/storage_cleanup.rs"#,
        r#"occupant.pid"#,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-host/src/storage_cleanup.rs"#,
        r#"own_user"#,
        r#"process ids and kernel process names"#,
    ),
    (
        r#"t3-host/src/storage_cleanup.rs"#,
        r#"path.display()"#,
        r#"a path on this machine's own file system; the operator needs it and the cleanup report shows it too"#,
    ),
    (
        r#"t3-host/src/storage_cleanup.rs"#,
        r#"printable(&mount.to_string_lossy())"#,
        r#"a path on this machine's own file system; the operator needs it and the cleanup report shows it too"#,
    ),
    (
        r#"t3-host/src/storage_cleanup.rs"#,
        r#"printable(&occupant.name)"#,
        r#"the kernel's process name and a path it holds, control characters removed"#,
    ),
    (
        r#"t3-host/src/storage_cleanup.rs"#,
        r#"printable(&path.to_string_lossy())"#,
        r#"a path on this machine's own file system; the operator needs it and the cleanup report shows it too"#,
    ),
    (
        r#"t3-host/src/storage_cleanup.rs"#,
        r#"removed"#,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-host/src/storage_cleanup.rs"#,
        r#"scan.namespaces"#,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-host/src/storage_cleanup.rs"#,
        r#"scan.skipped"#,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-mcp/src/transport.rs"#,
        r#"reason"#,
        r#"a name chosen by T3 code (static text or a closed enum)"#,
    ),
    (
        r#"t3-orchestration/src/adapters/claude.rs"#,
        r#"input.thread_id"#,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-orchestration/src/adapters/claude.rs"#,
        r#"phase"#,
        r#"a name chosen by T3 code (static text or a closed enum)"#,
    ),
    (
        r#"t3-orchestration/src/adapters/claude.rs"#,
        r#"thread"#,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-orchestration/src/composition.rs"#,
        r#"root.display()"#,
        r#"a path on this machine's own file system; the operator needs it and the cleanup report shows it too"#,
    ),
    (
        r#"t3-orchestration/src/ports/thread_project/pull_request_sync_reactor.rs"#,
        r#"key"#,
        r#"the pull request host and repository: public coordinates"#,
    ),
    (
        r#"t3-orchestration/src/ports/thread_project/pull_request_watch_reactor.rs"#,
        r#"life.ended(reason,date_ms(&self.services.clock.now().0).unwrap_or_default(),self.booted_at)"#,
        r#"ids, a pull request reference and counters (the TypeScript reactor logs the same fields)"#,
    ),
    (
        r#"t3-orchestration/src/ports/thread_project/pull_request_watch_reactor.rs"#,
        r#"life.ended("stopped",date_ms(&self.services.clock.now().0).unwrap_or_default(),self.booted_at)"#,
        r#"ids, a pull request reference and counters (the TypeScript reactor logs the same fields)"#,
    ),
    (
        r#"t3-orchestration/src/runtime/worker.rs"#,
        r#"row.id"#,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-orchestration/src/runtime/worker.rs"#,
        r#"skipped.effect_id"#,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-orchestration/src/runtime/worker.rs"#,
        r#"skipped.effect_type"#,
        r#"a name chosen by T3 code (static text or a closed enum)"#,
    ),
    (
        r#"t3-orchestration/src/runtime/worker.rs"#,
        r#"skipped.summary"#,
        r#"built by Error::loggable"#,
    ),
    (
        r#"t3-orchestration/src/runtime/worker.rs"#,
        r#"skipped.thread_id"#,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-preview/src/driver.rs"#,
        r#"count"#,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-preview/src/installer.rs"#,
        r#"name"#,
        r#"a directory name inside T3's own browser install folder"#,
    ),
    (
        r#"t3-project/src/service.rs"#,
        r#"input.project_id.0"#,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-provider/src/diagnostics.rs"#,
        r#"error"#,
        r#"a ServiceError category: a closed enum with fixed Display text"#,
    ),
    (
        r#"t3-provider/src/diagnostics.rs"#,
        r#"operation"#,
        r#"a name chosen by T3 code (static text or a closed enum)"#,
    ),
    (
        r#"t3-provider/src/diagnostics.rs"#,
        r#"Sensitive::new(cause)"#,
        r#"the Sensitive wrapper prints [REDACTED]"#,
    ),
    (
        r#"t3-provider/src/diagnostics.rs"#,
        r#"source_kind"#,
        r#"a name chosen by T3 code (static text or a closed enum)"#,
    ),
    (
        r#"t3-provider/src/diagnostics.rs"#,
        r#"source_line"#,
        r#"a name chosen by T3 code (static text or a closed enum)"#,
    ),
    (
        r#"t3-scheduler/src/service.rs"#,
        r#"attempt"#,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-server/src/adapters/acp_registry.rs"#,
        r#"instance.0"#,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-server/src/adapters/acp_registry.rs"#,
        r#"thread.0"#,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-server/src/adapters/launch.rs"#,
        r#"operation"#,
        r#"a name chosen by T3 code (static text or a closed enum)"#,
    ),
    (
        r#"t3-server/src/adapters/native_providers.rs"#,
        r#"reason"#,
        r#"fixed text chosen by T3 code (the call site says paths and environment values stay out of it)"#,
    ),
    (
        r#"t3-server/src/adapters/native_providers.rs"#,
        r#"spec.instance_id.0"#,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-server/src/adapters/orchestration.rs"#,
        r#"consumer"#,
        r#"a name chosen by T3 code (static text or a closed enum)"#,
    ),
    (
        r#"t3-server/src/adapters/orchestration.rs"#,
        r#"error"#,
        r#"built by Error::loggable when recorded (composition.rs)"#,
    ),
    (
        r#"t3-server/src/adapters/orchestration.rs"#,
        r#"failure.phase"#,
        r#"a name chosen by T3 code (static text or a closed enum)"#,
    ),
    (
        r#"t3-server/src/adapters/orchestration.rs"#,
        r#"failure.thread_id"#,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-server/src/adapters/orchestration.rs"#,
        r#"missed"#,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-server/src/adapters/persistence.rs"#,
        r#"degraded"#,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-server/src/adapters/project.rs"#,
        r#"project.id.0"#,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-server/src/adapters/project_setup.rs"#,
        r#"started.terminal_id"#,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-server/src/adapters/pull_requests.rs"#,
        r#"error.operation"#,
        r#"a name chosen by T3 code (static text or a closed enum)"#,
    ),
    (
        r#"t3-server/src/adapters/pull_requests.rs"#,
        r#"id.0.as_str()"#,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-server/src/adapters/scheduled_launch.rs"#,
        r#"command_id"#,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-server/src/handlers/host_leftovers.rs"#,
        r#"operation"#,
        r#"a name chosen by T3 code (static text or a closed enum)"#,
    ),
    (
        r#"t3-server/src/http/error.rs"#,
        r#"reason"#,
        r#"a name chosen by T3 code (static text or a closed enum)"#,
    ),
    (
        r#"t3-server/src/http/error.rs"#,
        r#"trace_id.0"#,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-server/src/runtime.rs"#,
        r#"error"#,
        r#"built with .loggable() just above"#,
    ),
    (
        r#"t3-server/src/runtime.rs"#,
        r#"rpc_methods_served"#,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-telemetry/src/logging.rs"#,
        r#"warning"#,
        r#"the operator's own OTLP environment diagnostics, logged before any exporter exists"#,
    ),
    (
        r#"t3-telemetry/src/observability.rs"#,
        r#"duration"#,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-telemetry/src/observability.rs"#,
        r#"readings.cpu_count"#,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-telemetry/src/observability.rs"#,
        r#"(self.growth_bytesasf64/MBasf64).round()asu64"#,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-telemetry/src/observability.rs"#,
        r#"(self.heap_used_bytesasf64/MBasf64).round()asu64"#,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-telemetry/src/observability.rs"#,
        r#"suspects"#,
        r#"T3 span names and byte counts"#,
    ),
    (
        r#"t3-telemetry/src/observability.rs"#,
        r#"tag"#,
        r#"validated by report_defect to a short identifier"#,
    ),
    (
        r#"t3-telemetry/src/rpc.rs"#,
        r#"aggregate(method)"#,
        r#"a WebSocket method name: a closed, compiled-in static set"#,
    ),
    (
        r#"t3-telemetry/src/rpc.rs"#,
        r#"format!("ws.rpc.{method}")"#,
        r#"a WebSocket method name: a closed, compiled-in static set"#,
    ),
    (
        r#"t3-telemetry/src/rpc.rs"#,
        r#"method"#,
        r#"a WebSocket method name: a closed, compiled-in static set"#,
    ),
    (
        r#"t3-usage/src/service.rs"#,
        r#"failed"#,
        r#"a number T3 computed"#,
    ),
];

fn crates_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            sources(&path, found);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            found.push(path);
        }
    }
}

/// One argument of a logging macro: `name = %expr`, `?expr`, `expr`.
struct Argument {
    expr: Expr,
}

fn field_name(input: ParseStream) -> syn::Result<()> {
    if input.peek(syn::LitStr) {
        input.parse::<syn::LitStr>()?;
    } else {
        Punctuated::<Ident, Token![.]>::parse_separated_nonempty(input)?;
    }
    Ok(())
}

fn arguments(input: ParseStream) -> syn::Result<Vec<Argument>> {
    let mut found = Vec::new();
    while !input.is_empty() {
        // `target: "x"` and `parent: expr` are not logged values.
        if input.peek(Ident) && input.peek2(Token![:]) && !input.peek2(Token![::]) {
            input.parse::<Ident>()?;
            input.parse::<Token![:]>()?;
            let value: Expr = input.parse()?;
            found.push(Argument { expr: value });
        } else {
            let fork = input.fork();
            if field_name(&fork).is_ok() && fork.peek(Token![=]) && !fork.peek(Token![==]) {
                field_name(input)?;
                input.parse::<Token![=]>()?;
            }
            if input.peek(Token![%]) {
                input.parse::<Token![%]>()?;
            } else if input.peek(Token![?]) {
                input.parse::<Token![?]>()?;
            }
            found.push(Argument {
                expr: input.parse()?,
            });
        }
        if input.is_empty() {
            break;
        }
        input.parse::<Token![,]>()?;
    }
    Ok(found)
}

/// Every logging call in `tokens`, whatever macro it sits inside.
fn calls(tokens: TokenStream, found: &mut Vec<TokenStream>) {
    let trees: Vec<TokenTree> = tokens.into_iter().collect();
    let mut index = 0;
    while index < trees.len() {
        if let TokenTree::Ident(ident) = &trees[index]
            && LEVELS.contains(&ident.to_string().as_str())
            && matches!(trees.get(index + 1), Some(TokenTree::Punct(bang)) if bang.as_char() == '!')
            && let Some(TokenTree::Group(group)) = trees.get(index + 2)
            && group.delimiter() != Delimiter::None
        {
            found.push(group.stream());
        }
        if let TokenTree::Group(group) = &trees[index] {
            calls(group.stream(), found);
        }
        index += 1;
    }
}

fn plain(expr: &Expr) -> String {
    quote::ToTokens::to_token_stream(expr)
        .to_string()
        .split_whitespace()
        .collect()
}

fn strip(mut expr: &Expr) -> &Expr {
    loop {
        expr = match expr {
            Expr::Paren(inner) => &inner.expr,
            Expr::Group(inner) => &inner.expr,
            Expr::Reference(inner) => &inner.expr,
            Expr::Unary(inner) if matches!(inner.op, syn::UnOp::Deref(_)) => &inner.expr,
            _ => return expr,
        }
    }
}

/// Safe by its shape alone.
fn safe_shape(expr: &Expr) -> bool {
    match strip(expr) {
        Expr::Lit(_) => true,
        Expr::MethodCall(call) => SAFE_METHODS.contains(&call.method.to_string().as_str()),
        Expr::Call(call) => matches!(
            strip(&call.func),
            Expr::Path(path)
                if path.path.segments.last().is_some_and(|segment| {
                    SAFE_FUNCTIONS.contains(&segment.ident.to_string().as_str())
                })
        ),
        // `Level::WARN` of `event!`.
        Expr::Path(path) => path
            .path
            .segments
            .first()
            .is_some_and(|segment| segment.ident == "Level"),
        _ => false,
    }
}

/// The `{name}` captures of a format string.
fn captures(format: &str) -> Vec<String> {
    let mut found = Vec::new();
    let chars: Vec<char> = format.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '{' {
            if chars.get(index + 1) == Some(&'{') {
                index += 2;
                continue;
            }
            let end = chars[index..]
                .iter()
                .position(|c| *c == '}')
                .map(|n| index + n);
            if let Some(end) = end {
                let inside: String = chars[index + 1..end].iter().collect();
                let name: String = inside.split(':').next().unwrap_or("").trim().to_owned();
                if !name.is_empty() && !name.chars().all(|c| c.is_ascii_digit()) {
                    found.push(name);
                }
                index = end;
            }
        }
        index += 1;
    }
    found
}

/// The unaudited arguments of every logging call in one file, as `(expression, call text)`.
fn findings(text: &str) -> Vec<(String, String)> {
    let tokens = TokenStream::from_str(text).expect("a file that lexes");
    let mut logging = Vec::new();
    calls(tokens, &mut logging);
    let mut unaudited = Vec::new();
    for call in logging {
        let shown: String = call.to_string().chars().take(160).collect();
        let parsed = match Parser::parse2(arguments, call.clone()) {
            Ok(parsed) => parsed,
            Err(error) => {
                unaudited.push((format!("<unparsed: {error}>"), shown));
                continue;
            }
        };
        for argument in parsed {
            if let Expr::Lit(literal) = strip(&argument.expr)
                && let syn::Lit::Str(format) = &literal.lit
            {
                for name in captures(&format.value()) {
                    unaudited.push((name, shown.clone()));
                }
                continue;
            }
            if !safe_shape(&argument.expr) {
                unaudited.push((plain(&argument.expr), shown.clone()));
            }
        }
    }
    unaudited
}

/// Audits every linked crate under `root`; returns the offenders and the files and calls seen.
fn audit(
    root: &Path,
    audited: &[(&str, &str, &str)],
) -> (BTreeSet<String>, BTreeSet<String>, usize, usize) {
    let mut crate_dirs: Vec<_> = std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.join("src").is_dir())
        .collect();
    crate_dirs.sort();
    let (mut files, mut calls_seen) = (0, 0usize);
    let (mut offenders, mut used) = (BTreeSet::new(), BTreeSet::new());
    for dir in crate_dirs {
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        if NOT_LINKED.iter().any(|(skipped, _)| *skipped == name) {
            continue;
        }
        let mut found = Vec::new();
        sources(&dir.join("src"), &mut found);
        for file in found {
            let relative = file
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            files += 1;
            let text = std::fs::read_to_string(&file).unwrap();
            let mut logging = Vec::new();
            calls(TokenStream::from_str(&text).unwrap(), &mut logging);
            calls_seen += logging.len();
            for (expression, call) in findings(&text) {
                if audited
                    .iter()
                    .any(|(file, expr, _)| *file == relative && *expr == expression)
                {
                    used.insert(format!("{relative}: `{expression}`"));
                } else {
                    offenders.insert(format!("{relative}: `{expression}` in `{call}`"));
                }
            }
        }
    }
    let stale = audited
        .iter()
        .map(|(file, expr, _)| format!("{file}: `{expr}`"))
        .filter(|entry| !used.contains(entry))
        .collect();
    (offenders, stale, files, calls_seen)
}

#[test]
fn every_log_argument_in_the_servers_crates_is_a_literal_a_renderer_or_audited() {
    let (offenders, stale, files, calls_seen) = audit(&crates_root(), AUDITED);
    assert!(
        files > 200 && calls_seen > 150,
        "{files} files, {calls_seen} calls"
    );
    assert!(
        offenders.is_empty() && stale.is_empty(),
        "{} unaudited log arguments (use `.loggable()` for an error, or add the argument to \
         AUDITED with why it is safe):\n{}\n\nAUDITED entries no call uses any more:\n{}",
        offenders.len(),
        offenders.into_iter().collect::<Vec<_>>().join("\n"),
        stale.into_iter().collect::<Vec<_>>().join("\n")
    );
}

fn flagged(source: &str) -> Vec<String> {
    findings(source).into_iter().map(|(expr, _)| expr).collect()
}

/// The review's bypasses of the earlier text scan, and the other spellings that scan could not
/// see. Each one must be reported; the sanctioned forms must not.
#[test]
fn the_audit_sees_every_way_to_spell_a_log_call_that_formats_a_value() {
    for (name, source, expected) in [
        (
            "an imported macro",
            "use tracing::warn; fn f(error: E) { warn!(%error, \"decode failed\"); }",
            vec!["error"],
        ),
        (
            "a positional argument",
            "fn f(error: E) { tracing::warn!(\"decode failed: {}\", error); }",
            vec!["error"],
        ),
        (
            "an inline capture",
            "fn f(error: E) { tracing::warn!(\"decode failed: {error:?}\"); }",
            vec!["error"],
        ),
        (
            "a renamed variable",
            "fn f(why: E) { tracing::error!(cause = ?why, \"x\"); }",
            vec!["why"],
        ),
        (
            "a macro inside select!",
            "async fn f() { tokio::select! { r = a => { if let Err(e) = r { warn!(\"failed: {}\", e); } } } }",
            vec!["e"],
        ),
        (
            "a stringified error",
            "fn f(error: E) { tracing::warn!(\"failed: {}\", error.to_string()); }",
            vec!["error.to_string()"],
        ),
        (
            "a debug-formatted struct field",
            "fn f(row: R) { tracing::info!(label = %row.label, \"seen\"); }",
            vec!["row.label"],
        ),
        (
            "an event! call with a target",
            "fn f(v: V) { tracing::event!(target: \"x\", Level::WARN, value = %v, \"seen\"); }",
            vec!["v"],
        ),
        (
            "a span field",
            "fn f(title: T) { let _ = tracing::info_span!(\"op\", title = %title); }",
            vec!["title"],
        ),
        (
            "a macro in a nested closure",
            "fn f() { run(|| async move { tracing::debug!(\"x {}\", payload); }); }",
            vec!["payload"],
        ),
    ] {
        assert_eq!(flagged(source), expected, "{name}");
    }
    for (name, source) in [
        (
            "a literal",
            "fn f() { tracing::warn!(\"cannot read settings\"); }",
        ),
        (
            "the sanctioned error rendering",
            "fn f(e: E) { tracing::warn!(error = %e.loggable(), \"x\"); warn!(\"{}\", e.loggable()); }",
        ),
        (
            "a counter",
            "fn f(v: V) { tracing::warn!(n = v.len(), kind = ?v.kind(), \"x\"); }",
        ),
        (
            "a task failure",
            "fn f(e: J) { tracing::error!(\"x: {}\", task_failure(&e)); }",
        ),
        (
            "a doubled brace",
            "fn f() { tracing::warn!(\"a {{error}} b\"); }",
        ),
        ("a comment", "fn f() { // tracing::warn!(\"{}\", error)\n }"),
        ("a string", "fn f() { let s = \"tracing::warn!(error)\"; }"),
    ] {
        assert_eq!(flagged(source), Vec::<String>::new(), "{name}");
    }
}

/// The whole-directory walk, on a planted crate: the bypass the review used (an imported macro
/// and a positional argument in a `.rs` file under `src`) fails the audit.
#[test]
fn a_planted_file_with_the_reviewers_two_bypasses_fails_the_audit() {
    let root = tempfile::tempdir().unwrap();
    let src = root.path().join("t3-planted/src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("lib.rs"),
        "use tracing::warn;\n\
         pub fn a(error: std::io::Error) { tracing::warn!(\"decode failed: {}\", error); }\n\
         pub fn b(error: std::io::Error) { warn!(%error, \"decode failed\"); }\n\
         pub fn c(error: std::io::Error) { warn!(error = %error.loggable(), \"fine\"); }\n",
    )
    .unwrap();
    let (offenders, stale, files, calls) = audit(root.path(), &[]);
    assert_eq!((files, calls, stale.len()), (1, 3, 0));
    assert_eq!(offenders.len(), 2, "{offenders:?}");
    assert!(offenders.iter().all(|o| o.contains("`error`")));
    // An entry that lists a call nobody makes is reported, so the table cannot rot.
    let (_, stale, ..) = audit(root.path(), &[("t3-planted/src/lib.rs", "gone", "x")]);
    assert_eq!(stale.len(), 1);
}
