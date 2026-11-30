//! The privacy audit of every log line the running server can write.
//!
//! Log lines reach stderr, files and, when configured, an OTLP exporter, and the telemetry layer
//! only scrubs credential-shaped text. What a log call formats must therefore be known to be safe:
//! a Serde error quotes the value it rejected, and a stored label, title, prompt or projection
//! value is somebody's text. This test reads the *tokens* of every `.rs` file under `src` in the
//! crates the server links, so an imported macro, a macro inside `select!`, a positional argument
//! and an inline `{name}` capture are all found however they are spelled.
//!
//! ## What may be logged (an allowlist of sources, not of names)
//!
//! Every value a logging call (`trace!` .. `error!`, `event!`, the span macros, `log::log!`), an
//! `#[instrument(fields(..))]` attribute or a span `record` call carries must be one of
//!
//! - a literal, a `Level::X` path, a cast to a number, a comparison or arithmetic on those;
//! - a call of a sanctioned renderer (`.loggable()`, `task_failure`, `error_kind`, `type_name`)
//!   or of a counter-like method (`len`, `count`, `is_*`, `as_millis` ...), whose *definitions*
//!   are themselves audited: a type may not define `len` or `error_kind` that returns text, and
//!   the sanctioned renderers may be defined only where `SANCTIONED_DEFINITIONS` says;
//! - a parameter of the enclosing function whose declared type cannot carry text (a number, a
//!   flag, a `&'static str`, a typed id, a path, a duration or an already-redacted `LogSafe`):
//!   a helper that logs a `&str` or `String` argument is refused whatever its callers do, because
//!   this audit sees the helper and not its callers;
//! - listed in `AUDITED` for *that function in that file*, with how many times the call formats
//!   it and why it is safe. A second use in the same function, or the same name in another
//!   function, is a new unaudited argument.
//!
//! Spellings the audit cannot see through are refused instead: a `use` that renames `tracing` or
//! `log` or one of their macros, a `macro_rules!` that wraps a logging macro, an `#[instrument]`
//! without `skip_all` or with `err`/`ret`, span `record_all` and `set_attribute`, a Cargo rename of
//! the logging crates, and a `let` that shadows a sanctioned renderer. Crates the server does not
//! link are listed in `NOT_LINKED` with the reason.

#![allow(clippy::unwrap_used)]

use proc_macro2::{Delimiter, Group, TokenStream, TokenTree};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    str::FromStr,
};
use syn::{
    BinOp, Expr, Ident, Token, UnOp,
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

/// Crates and modules a `use ... as ...` or `extern crate ... as ...` must not rename, because the
/// audit finds macro calls by name.
const LOGGING_CRATES: &[&str] = &["tracing", "log", "tracing_core", "tracing_attributes"];

/// Methods whose result is a number or a flag. `COUNTER_DEFINITIONS` makes that true of every
/// definition of the name in the server's crates.
const COUNTER_METHODS: &[&str] = &[
    "len",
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

/// The return types a counter-like method may declare.
const COUNTER_RETURNS: &[&str] = &[
    "usize", "u8", "u16", "u32", "u64", "u128", "isize", "i8", "i16", "i32", "i64", "i128", "f32",
    "f64", "bool",
];

/// Functions and methods that render a value for a log line. Their definitions are audited.
const RENDERERS: &[&str] = &["loggable", "task_failure", "error_kind", "type_name"];

/// The only places a renderer may be defined: file, name, number of definitions. A definition
/// anywhere else (a local `fn error_kind(s: &str) -> &str { s }`) is refused.
const SANCTIONED_DEFINITIONS: &[(&str, &str, usize)] = &[
    // The trait and its three blanket impls, and the text every inherent rendering returns.
    ("t3-contracts/src/log_safe.rs", "loggable", 4),
    ("t3-contracts/src/log_safe.rs", "task_failure", 1),
    // The richer inherent renderings: each an exhaustive match over one error enum that names
    // the variant and closed facts (a code, a kind, a count) and never a message.
    ("t3-orchestration/src/error.rs", "loggable", 1),
    ("t3-orchestration/src/error.rs", "task_failure", 1),
    ("t3-persistence/src/error.rs", "loggable", 1),
    ("t3-config/src/lib.rs", "loggable", 1),
    ("t3-preview/src/lib.rs", "loggable", 1),
    ("t3-cloud/src/lib.rs", "loggable", 1),
    ("t3-git/src/lib.rs", "loggable", 1),
    ("t3-project/src/lib.rs", "loggable", 1),
    ("t3-terminal/src/lib.rs", "loggable", 1),
    ("t3-provider/src/sensitive.rs", "loggable", 1),
    // A closed vocabulary over `ProcessError`.
    ("t3-server/src/adapters/host_leftovers.rs", "error_kind", 1),
];

/// Methods that give back their receiver's text or something that prints as it; a bare parameter
/// seen through one of these is still the parameter.
const TRANSPARENT_METHODS: &[&str] = &[
    "to_string",
    "as_str",
    "display",
    "clone",
    "as_ref",
    "to_owned",
    "to_string_lossy",
    "as_deref",
];

/// A field or method whose call is audited as one site.
const SPAN_METHODS: &[&str] = &["record_all", "set_attribute", "add_event"];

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
    /// `name = value`: a field, not part of the message.
    named: bool,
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
            found.push(Argument {
                expr: value,
                named: true,
            });
        } else {
            let fork = input.fork();
            let mut named = false;
            if field_name(&fork).is_ok() && fork.peek(Token![=]) && !fork.peek(Token![==]) {
                field_name(input)?;
                input.parse::<Token![=]>()?;
                named = true;
            }
            if input.peek(Token![%]) {
                input.parse::<Token![%]>()?;
            } else if input.peek(Token![?]) {
                input.parse::<Token![?]>()?;
            }
            found.push(Argument {
                expr: input.parse()?,
                named,
            });
        }
        if input.is_empty() {
            break;
        }
        input.parse::<Token![,]>()?;
    }
    Ok(found)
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
            Expr::Unary(inner) if matches!(inner.op, UnOp::Deref(_)) => &inner.expr,
            _ => return expr,
        }
    }
}

fn last_segment(path: &syn::Path) -> String {
    path.segments
        .last()
        .map(|segment| segment.ident.to_string())
        .unwrap_or_default()
}

/// `Level::WARN`, `tracing::Level::WARN`, `log::Level::Warn`: the level argument of `event!`,
/// `span!` and `log!`.
fn is_level(path: &syn::Path) -> bool {
    let names: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
    names.len() >= 2
        && names[names.len() - 2] == "Level"
        && ["TRACE", "DEBUG", "INFO", "WARN", "ERROR"]
            .iter()
            .chain(&["Trace", "Debug", "Info", "Warn", "Error"])
            .any(|level| *level == names[names.len() - 1])
}

fn numeric_type(ty: &syn::Type) -> bool {
    matches!(ty, syn::Type::Path(path)
        if path.qself.is_none()
            && path.path.segments.len() == 1
            && COUNTER_RETURNS.contains(&last_segment(&path.path).as_str()))
}

/// Safe by its shape alone: it cannot carry text.
fn safe_shape(expr: &Expr) -> bool {
    match strip(expr) {
        Expr::Lit(_) => true,
        Expr::Path(path) => is_level(&path.path),
        Expr::Cast(cast) => numeric_type(&cast.ty),
        Expr::Unary(unary) => matches!(unary.op, UnOp::Not(_) | UnOp::Neg(_)),
        Expr::Binary(binary) => match binary.op {
            BinOp::Eq(_)
            | BinOp::Ne(_)
            | BinOp::Lt(_)
            | BinOp::Le(_)
            | BinOp::Gt(_)
            | BinOp::Ge(_)
            | BinOp::And(_)
            | BinOp::Or(_) => true,
            // `String + &str` is text, so arithmetic is safe only on safe operands.
            _ => safe_shape(&binary.left) && safe_shape(&binary.right),
        },
        Expr::MethodCall(call) => {
            let name = call.method.to_string();
            name == "loggable" || COUNTER_METHODS.contains(&name.as_str())
        }
        Expr::Call(call) => matches!(
            strip(&call.func),
            Expr::Path(path)
                if RENDERERS.contains(&last_segment(&path.path).as_str())
                    && last_segment(&path.path) != "loggable"
        ),
        _ => false,
    }
}

/// The name of the parameter this expression is, directly or through a method that returns the
/// same text (`tag`, `tag.as_str()`, `path.display()`).
fn bare_name(expr: &Expr) -> Option<String> {
    match strip(expr) {
        Expr::Path(path) if path.qself.is_none() && path.path.segments.len() == 1 => {
            Some(last_segment(&path.path))
        }
        Expr::MethodCall(call)
            if call.args.is_empty()
                && TRANSPARENT_METHODS.contains(&call.method.to_string().as_str()) =>
        {
            bare_name(&call.receiver)
        }
        _ => None,
    }
}

/// A parameter type that cannot carry arbitrary text: a number, a flag, a `&'static str`, a path
/// on this machine, a duration, a value that is already redacted, or a type in `closed` (an enum
/// with only unit variants, or an id made by `string_id!`). `ty` is the type's tokens.
fn safe_parameter_type(ty: &str, closed: &BTreeSet<String>) -> bool {
    let spaced = ty
        .replace('&', " & ")
        .replace('<', " < ")
        .replace('>', " > ")
        .replace("::", " :: ");
    let words: Vec<&str> = spaced
        .split_whitespace()
        .filter(|word| !matches!(*word, "&" | "mut" | "<" | ">" | "Option" | "dyn" | "impl"))
        .collect();
    let identifier = |word: &str| {
        !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    if words == ["'static", "str"] {
        return true;
    }
    if words
        .iter()
        .any(|word| ["LogSafe", "LoggableError", "Loggable"].contains(word))
    {
        return true;
    }
    let path_only = words.iter().all(|word| *word == "::" || identifier(word));
    let name = words.iter().rev().find(|word| identifier(word)).copied();
    path_only
        && name.is_some_and(|name| {
            COUNTER_RETURNS.contains(&name)
                || name == "char"
                || matches!(name, "Duration" | "Path" | "PathBuf")
                || closed.contains(name)
        })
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

/// Where in the source a token sits: the enclosing function, impl and its parameters.
#[derive(Clone, Default)]
struct Context {
    /// `Type::name` of the enclosing function, or `-` outside any.
    function: String,
    impl_type: String,
    parameters: Vec<(String, String)>,
}

/// One value a log call or span carries that is not safe by its shape.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Finding {
    function: String,
    expr: String,
    call: String,
    /// `AUDITED` may list it. Structural refusals (a helper's parameter, a rename, an
    /// `#[instrument]` without `skip_all`) must be fixed in the code.
    auditable: bool,
}

struct Definition {
    name: String,
    function: String,
    returns: String,
}

#[derive(Default)]
struct Scan {
    closed: BTreeSet<String>,
    /// Names bound to a span in this file: `let s = tracing::info_span!(..)`.
    span_bindings: BTreeSet<String>,
    findings: Vec<Finding>,
    definitions: Vec<Definition>,
    calls_seen: usize,
}

fn punct(tree: Option<&TokenTree>, c: char) -> bool {
    matches!(tree, Some(TokenTree::Punct(p)) if p.as_char() == c)
}

fn ident_of(tree: Option<&TokenTree>) -> Option<String> {
    match tree {
        Some(TokenTree::Ident(ident)) => Some(ident.to_string()),
        _ => None,
    }
}

fn is_brace(tree: Option<&TokenTree>) -> bool {
    matches!(tree, Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Brace)
}

/// The index after the `<...>` that starts at `at`.
fn skip_angles(trees: &[TokenTree], at: usize) -> usize {
    let mut depth = 0i32;
    let mut index = at;
    while index < trees.len() {
        if let TokenTree::Punct(p) = &trees[index] {
            let arrow = index > 0
                && matches!(&trees[index - 1], TokenTree::Punct(q) if q.as_char() == '-' || q.as_char() == '=');
            match p.as_char() {
                '<' => depth += 1,
                '>' if !arrow => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                return index + 1;
            }
        }
        index += 1;
    }
    index
}

/// Splits a token list at its top-level commas (angle brackets nest).
fn split_commas(trees: &[TokenTree]) -> Vec<Vec<TokenTree>> {
    let mut parts = vec![Vec::new()];
    let mut depth = 0i32;
    for (index, tree) in trees.iter().enumerate() {
        if let TokenTree::Punct(p) = tree {
            let arrow = index > 0
                && matches!(&trees[index - 1], TokenTree::Punct(q) if q.as_char() == '-' || q.as_char() == '=');
            match p.as_char() {
                '<' => depth += 1,
                '>' if !arrow => depth -= 1,
                ',' if depth <= 0 => {
                    parts.push(Vec::new());
                    continue;
                }
                _ => {}
            }
        }
        parts.last_mut().unwrap().push(tree.clone());
    }
    parts.retain(|part| !part.is_empty());
    parts
}

fn text(trees: &[TokenTree]) -> String {
    trees
        .iter()
        .cloned()
        .collect::<TokenStream>()
        .to_string()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// `name: Type` pairs of a parameter list.
fn parameters(group: &Group) -> Vec<(String, String)> {
    let trees: Vec<TokenTree> = group.stream().into_iter().collect();
    let mut found = Vec::new();
    for part in split_commas(&trees) {
        let colon = (0..part.len()).find(|&k| {
            punct(part.get(k), ':')
                && !punct(part.get(k + 1), ':')
                && (k == 0 || !punct(part.get(k - 1), ':'))
        });
        if let Some(k) = colon
            && k > 0
            && let Some(name) = ident_of(part.get(k - 1))
        {
            found.push((name, text(&part[k + 1..])));
        }
    }
    found
}

/// The first type name of an `impl` or `trait` header: `impl<T> Tr for &'a Foo<T>` is `Foo`.
fn type_head(header: &[TokenTree]) -> String {
    let after_for = header
        .iter()
        .rposition(|tree| matches!(tree, TokenTree::Ident(i) if i == "for"));
    let header = match after_for {
        Some(at) => &header[at + 1..],
        None => header,
    };
    let mut index = 0;
    // `impl<T: Bound>` generics come first when there is no `for`.
    if after_for.is_none() && punct(header.first(), '<') {
        index = skip_angles(header, 0);
    }
    let mut name = String::new();
    while index < header.len() {
        match &header[index] {
            TokenTree::Punct(p) if p.as_char() == '\'' => index += 1,
            TokenTree::Ident(ident) => {
                let ident = ident.to_string();
                if !["dyn", "mut", "const", "unsafe", "impl", "where"].contains(&ident.as_str()) {
                    name = ident;
                    if punct(header.get(index + 1), ':') && punct(header.get(index + 2), ':') {
                        index += 2;
                    } else {
                        break;
                    }
                }
            }
            _ => {}
        }
        index += 1;
    }
    name
}

impl Scan {
    fn add(&mut self, context: &Context, expr: String, call: &str, auditable: bool) {
        self.findings.push(Finding {
            function: if context.function.is_empty() {
                "-".to_owned()
            } else {
                context.function.clone()
            },
            expr,
            call: call.chars().take(160).collect(),
            auditable,
        });
    }

    /// Classifies one logged value.
    fn value(&mut self, context: &Context, expr: &Expr, call: &str) {
        if safe_shape(expr) {
            return;
        }
        if let Some(name) = bare_name(expr)
            && let Some((_, ty)) = context.parameters.iter().find(|(n, _)| *n == name)
        {
            if !safe_parameter_type(ty, &self.closed) {
                self.add(
                    context,
                    format!("{} (parameter `{name}: {ty}`)", plain(expr)),
                    call,
                    false,
                );
            }
            return;
        }
        self.add(context, plain(strip(expr)), call, true);
    }

    fn walk(&mut self, tokens: TokenStream, context: &Context) {
        let trees: Vec<TokenTree> = tokens.into_iter().collect();
        let mut index = 0;
        while index < trees.len() {
            match &trees[index] {
                TokenTree::Ident(ident) => {
                    let name = ident.to_string();
                    match name.as_str() {
                        "fn" if ident_of(trees.get(index + 1)).is_some() => {
                            index = self.function(&trees, index, context);
                            continue;
                        }
                        "impl" | "trait" => {
                            let end = (index + 1..trees.len())
                                .find(|&j| is_brace(trees.get(j)) || punct(trees.get(j), ';'));
                            if let Some(end) = end
                                && let TokenTree::Group(body) = &trees[end]
                                && body.delimiter() == Delimiter::Brace
                            {
                                let inner = Context {
                                    impl_type: type_head(&trees[index + 1..end]),
                                    ..context.clone()
                                };
                                self.walk(body.stream(), &inner);
                                index = end + 1;
                                continue;
                            }
                        }
                        "use" | "extern"
                            if name == "use"
                                || ident_of(trees.get(index + 1)).as_deref() == Some("crate") =>
                        {
                            let end = (index..trees.len())
                                .find(|&j| punct(trees.get(j), ';'))
                                .unwrap_or(trees.len());
                            self.rename(&trees[index..end], context);
                            index = end;
                            continue;
                        }
                        "let" => {
                            let mut at = index + 1;
                            if ident_of(trees.get(at)).as_deref() == Some("mut") {
                                at += 1;
                            }
                            let statement_end = (at..trees.len())
                                .find(|&j| punct(trees.get(j), ';'))
                                .unwrap_or(trees.len());
                            if let Some(bound) = ident_of(trees.get(at))
                                && trees[at..statement_end].iter().any(|tree| {
                                    matches!(tree, TokenTree::Ident(i) if i.to_string().to_lowercase().contains("span"))
                                })
                            {
                                self.span_bindings.insert(bound);
                            }
                            if let Some(bound) = ident_of(trees.get(at))
                                && RENDERERS.contains(&bound.as_str())
                            {
                                self.add(
                                    context,
                                    format!("<a binding named `{bound}` shadows the renderer>"),
                                    &bound,
                                    false,
                                );
                            }
                        }
                        "LogText"
                            if punct(trees.get(index + 1), ':')
                                && punct(trees.get(index + 2), ':')
                                && ident_of(trees.get(index + 3)).as_deref() == Some("new")
                                && !context.function.ends_with("loggable") =>
                        {
                            self.add(
                                context,
                                "<LogText::new outside a `loggable()`>".to_owned(),
                                "LogText::new",
                                false,
                            );
                        }
                        "macro_rules" if punct(trees.get(index + 1), '!') => {
                            if let Some(TokenTree::Group(body)) = trees.get(index + 3) {
                                if mentions_logging(body.stream()) {
                                    let macro_name =
                                        ident_of(trees.get(index + 2)).unwrap_or_default();
                                    self.add(
                                        context,
                                        format!(
                                            "<macro_rules! {macro_name} wraps a logging macro>"
                                        ),
                                        &macro_name,
                                        false,
                                    );
                                }
                                index += 4;
                                continue;
                            }
                        }
                        name if LOG_MACROS.contains(&name)
                            && punct(trees.get(index + 1), '!')
                            && matches!(trees.get(index + 2), Some(TokenTree::Group(g)) if g.delimiter() != Delimiter::None) =>
                        {
                            if let Some(TokenTree::Group(group)) = trees.get(index + 2) {
                                self.log_call(group, context);
                            }
                        }
                        _ => {}
                    }
                }
                TokenTree::Punct(p) if p.as_char() == '#' => {
                    let mut at = index + 1;
                    if punct(trees.get(at), '!') {
                        at += 1;
                    }
                    if let Some(TokenTree::Group(group)) = trees.get(at)
                        && group.delimiter() == Delimiter::Bracket
                    {
                        self.attribute(group, context);
                        self.transparent(group, &trees[at + 1..], context);
                        index = at + 1;
                        continue;
                    }
                }
                TokenTree::Punct(p) if p.as_char() == '.' => {
                    if let Some(method) = ident_of(trees.get(index + 1))
                        && let Some(TokenTree::Group(group)) = trees.get(index + 2)
                        && group.delimiter() == Delimiter::Parenthesis
                    {
                        self.method(&trees[..index], &method, group, context);
                    }
                }
                TokenTree::Group(group) => self.walk(group.stream(), context),
                _ => {}
            }
            index += 1;
        }
    }

    /// A `fn` item at `at`; returns the index after it.
    fn function(&mut self, trees: &[TokenTree], at: usize, context: &Context) -> usize {
        let name = ident_of(trees.get(at + 1)).unwrap_or_default();
        let mut index = at + 2;
        if punct(trees.get(index), '<') {
            index = skip_angles(trees, index);
        }
        let parameters_group = match trees.get(index) {
            Some(TokenTree::Group(group)) if group.delimiter() == Delimiter::Parenthesis => {
                Some(group.clone())
            }
            _ => None,
        };
        let Some(parameters_group) = parameters_group else {
            return at + 2;
        };
        index += 1;
        let mut returns = String::new();
        if punct(trees.get(index), '-') && punct(trees.get(index + 1), '>') {
            let end = (index + 2..trees.len())
                .find(|&j| {
                    is_brace(trees.get(j))
                        || punct(trees.get(j), ';')
                        || ident_of(trees.get(j)).as_deref() == Some("where")
                })
                .unwrap_or(trees.len());
            returns = text(&trees[index + 2..end]);
            index = end;
        }
        let end = (index..trees.len())
            .find(|&j| is_brace(trees.get(j)) || punct(trees.get(j), ';'))
            .unwrap_or(trees.len());
        let function = if !context.function.is_empty() && context.function != "-" {
            format!("{}::{name}", context.function)
        } else if context.impl_type.is_empty() {
            name.clone()
        } else {
            format!("{}::{name}", context.impl_type)
        };
        self.definitions.push(Definition {
            name: name.clone(),
            function: function.clone(),
            returns,
        });
        if let Some(TokenTree::Group(body)) = trees.get(end)
            && body.delimiter() == Delimiter::Brace
        {
            let inner = Context {
                function,
                impl_type: context.impl_type.clone(),
                parameters: parameters(&parameters_group),
            };
            self.walk(body.stream(), &inner);
        }
        end + 1
    }

    /// A `use` or `extern crate` statement.
    fn rename(&mut self, statement: &[TokenTree], context: &Context) {
        let mut idents = Vec::new();
        fn collect(trees: &[TokenTree], idents: &mut Vec<String>) {
            for tree in trees {
                match tree {
                    TokenTree::Ident(ident) => idents.push(ident.to_string()),
                    TokenTree::Group(group) => {
                        let inner: Vec<TokenTree> = group.stream().into_iter().collect();
                        collect(&inner, idents);
                    }
                    _ => {}
                }
            }
        }
        collect(statement, &mut idents);
        let renames = idents
            .windows(2)
            .any(|pair| pair[0] == "as" && pair[1] != "_");
        if renames && idents.iter().any(|i| LOGGING_CRATES.contains(&i.as_str())) {
            self.add(
                context,
                format!(
                    "<a rename of a logging crate or macro: {}>",
                    text(statement)
                ),
                &text(statement),
                false,
            );
        }
    }

    /// The arguments of a logging macro call.
    fn log_call(&mut self, group: &Group, context: &Context) {
        self.calls_seen += 1;
        let call = group.stream().to_string();
        let parsed = match Parser::parse2(arguments, group.stream()) {
            Ok(parsed) => parsed,
            Err(error) => {
                self.add(context, format!("<unparsed: {error}>"), &call, false);
                return;
            }
        };
        let mut message_seen = false;
        for argument in parsed {
            if let Expr::Lit(literal) = strip(&argument.expr)
                && let syn::Lit::Str(format) = &literal.lit
            {
                if !argument.named && !message_seen {
                    message_seen = true;
                    for name in captures(&format.value()) {
                        let inline = syn::parse_str::<Expr>(&name)
                            .unwrap_or_else(|_| syn::parse_quote!(unparsed_capture));
                        self.value(context, &inline, &call);
                    }
                }
                continue;
            }
            self.value(context, &argument.expr, &call);
        }
    }

    /// `#[error(transparent)]` over a JSON or I/O payload: `source()` then skips the payload, so
    /// `loggable()` cannot see its kind. `#[error("{0}")]` prints the same and keeps it.
    fn transparent(&mut self, attribute: &Group, after: &[TokenTree], context: &Context) {
        let trees: Vec<TokenTree> = attribute.stream().into_iter().collect();
        let transparent = matches!(
            (trees.first(), trees.get(1)),
            (Some(TokenTree::Ident(error)), Some(TokenTree::Group(inner)))
                if error == "error" && inner.stream().to_string() == "transparent"
        );
        if !transparent {
            return;
        }
        let end = after
            .iter()
            .position(|tree| punct(Some(tree), ','))
            .unwrap_or(after.len());
        let variant = text(&after[..end]);
        if variant.contains("serde_json :: Error") || variant.contains("io :: Error") {
            self.add(
                context,
                format!("<#[error(transparent)] over a JSON or I/O payload hides it from loggable(): {variant}>"),
                &variant,
                false,
            );
        }
    }

    /// `#[instrument(...)]` in any spelling.
    fn attribute(&mut self, group: &Group, context: &Context) {
        let trees: Vec<TokenTree> = group.stream().into_iter().collect();
        let Some(at) = trees
            .iter()
            .position(|tree| matches!(tree, TokenTree::Ident(i) if i == "instrument"))
        else {
            return;
        };
        let shown = text(&trees);
        let arguments_group = match trees.get(at + 1) {
            Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis => Some(g.clone()),
            _ => None,
        };
        let inner: Vec<TokenTree> = arguments_group
            .as_ref()
            .map(|g| g.stream().into_iter().collect())
            .unwrap_or_default();
        let parts = split_commas(&inner);
        let head = |part: &Vec<TokenTree>| ident_of(part.first()).unwrap_or_default();
        if !parts.iter().any(|part| head(part) == "skip_all") {
            self.add(
                context,
                format!("<#[instrument] without skip_all: {shown}>"),
                &shown,
                false,
            );
        }
        for part in &parts {
            match head(part).as_str() {
                "err" | "ret" => self.add(
                    context,
                    format!("<#[instrument] logs a result: {shown}>"),
                    &shown,
                    false,
                ),
                "fields" => {
                    if let Some(TokenTree::Group(fields)) = part.get(1) {
                        match Parser::parse2(arguments, fields.stream()) {
                            Ok(values) => {
                                for value in values {
                                    self.value(context, &value.expr, &shown);
                                }
                            }
                            Err(error) => {
                                self.add(context, format!("<unparsed: {error}>"), &shown, false)
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Span methods that attach a value: `record(name, value)`, `record_all`, `set_attribute`.
    fn method(&mut self, before: &[TokenTree], method: &str, group: &Group, context: &Context) {
        let trees: Vec<TokenTree> = group.stream().into_iter().collect();
        let args = split_commas(&trees);
        // The receiver is a span when its name says so, or it was bound from a span macro.
        let spanlike = before.iter().rev().take(6).any(|tree| {
            matches!(tree, TokenTree::Ident(i) if i.to_string().to_lowercase().contains("span"))
        }) || ident_of(before.last()).is_some_and(|name| self.span_bindings.contains(&name));
        let shown = format!(".{method}({})", group.stream());
        if SPAN_METHODS.contains(&method) {
            self.add(
                context,
                format!("<span method `{method}` attaches values the audit cannot see>"),
                &shown,
                false,
            );
        } else if method == "record" && spanlike && args.len() >= 2 {
            for arg in &args[1..] {
                let stream: TokenStream = arg.iter().cloned().collect();
                match syn::parse2::<Expr>(stream) {
                    Ok(expr) => self.value(context, &expr, &shown),
                    Err(error) => self.add(context, format!("<unparsed: {error}>"), &shown, false),
                }
            }
        }
    }
}

/// Whether a macro body calls a logging macro.
fn mentions_logging(tokens: TokenStream) -> bool {
    let trees: Vec<TokenTree> = tokens.into_iter().collect();
    trees.iter().enumerate().any(|(index, tree)| match tree {
        TokenTree::Ident(ident) => {
            LOG_MACROS.contains(&ident.to_string().as_str()) && punct(trees.get(index + 1), '!')
        }
        TokenTree::Group(group) => mentions_logging(group.stream()),
        _ => false,
    })
}

/// The types in `text` that cannot carry text: enums whose variants have no fields, and the ids
/// `string_id!` makes. A name that is also an enum with fields somewhere is in `open`.
fn vocabulary(
    tokens: TokenStream,
    closed: &mut BTreeSet<String>,
    open: &mut BTreeSet<String>,
    aliases: &mut Vec<(String, String)>,
) {
    let trees: Vec<TokenTree> = tokens.into_iter().collect();
    for (index, tree) in trees.iter().enumerate() {
        match tree {
            TokenTree::Ident(ident) if ident == "enum" => {
                if let Some(name) = ident_of(trees.get(index + 1))
                    && let Some(TokenTree::Group(body)) = (index + 2..trees.len())
                        .find(|&j| is_brace(trees.get(j)))
                        .map(|j| trees[j].clone())
                {
                    let variants: Vec<TokenTree> = body.stream().into_iter().collect();
                    let unit = split_commas(&variants).iter().all(|variant| {
                        let mut rest = variant.as_slice();
                        // Skip `#[attribute]`s.
                        while punct(rest.first(), '#') {
                            rest = rest.get(2..).unwrap_or(&[]);
                        }
                        matches!(rest, [TokenTree::Ident(_)])
                            || matches!(rest, [TokenTree::Ident(_), TokenTree::Punct(p), TokenTree::Literal(_)] if p.as_char() == '=')
                    });
                    if unit {
                        closed.insert(name);
                    } else {
                        open.insert(name);
                    }
                }
            }
            TokenTree::Ident(ident) if ident == "string_id" && punct(trees.get(index + 1), '!') => {
                if let Some(TokenTree::Group(group)) = trees.get(index + 2) {
                    for tree in group.stream() {
                        if let TokenTree::Ident(name) = tree {
                            closed.insert(name.to_string());
                        }
                    }
                }
            }
            // `use a::Target as Alias;` and `type Alias = path::Target;`
            TokenTree::Ident(ident) if ident == "as" => {
                if let (Some(target), Some(alias)) = (
                    index.checked_sub(1).and_then(|i| ident_of(trees.get(i))),
                    ident_of(trees.get(index + 1)),
                ) {
                    aliases.push((alias, target));
                }
            }
            TokenTree::Ident(ident) if ident == "type" => {
                if let Some(alias) = ident_of(trees.get(index + 1))
                    && let Some(end) = (index + 2..trees.len()).find(|&j| punct(trees.get(j), ';'))
                    && punct(trees.get(index + 2), '=')
                    && let Some(target) = ident_of(trees.get(end - 1))
                {
                    aliases.push((alias, target));
                }
            }
            TokenTree::Group(group) => vocabulary(group.stream(), closed, open, aliases),
            _ => {}
        }
    }
}

fn vocabulary_of(texts: &[&str]) -> BTreeSet<String> {
    let (mut closed, mut open, mut aliases) = (BTreeSet::new(), BTreeSet::new(), Vec::new());
    for text in texts {
        vocabulary(
            TokenStream::from_str(text).expect("a file that lexes"),
            &mut closed,
            &mut open,
            &mut aliases,
        );
    }
    // An alias of a closed type is closed, however many renames deep.
    loop {
        let before = closed.len();
        for (alias, target) in &aliases {
            if closed.contains(target) && !open.contains(alias) {
                closed.insert(alias.clone());
            }
        }
        if closed.len() == before {
            break;
        }
    }
    closed.retain(|name| !open.contains(name));
    closed
}

fn scan(text: &str, closed: &BTreeSet<String>) -> Scan {
    let tokens = TokenStream::from_str(text).expect("a file that lexes");
    let mut scan = Scan {
        closed: closed.clone(),
        ..Scan::default()
    };
    scan.walk(tokens, &Context::default());
    scan
}

type Audited = (
    &'static str,
    &'static str,
    &'static str,
    usize,
    &'static str,
);

/// The result of auditing a set of files.
#[derive(Default)]
struct Report {
    offenders: BTreeSet<String>,
    stale: BTreeSet<String>,
    files: usize,
    calls_seen: usize,
    /// `(file, function, expr)` of each auditable finding with its count, for the table.
    sites: BTreeMap<(String, String, String), usize>,
}

/// Audits `(relative path, text)` pairs against the table and the definition rules.
fn audit_files(files: &[(String, String)], audited: &[Audited]) -> Report {
    let mut report = Report::default();
    let mut definitions: BTreeMap<(String, String), usize> = BTreeMap::new();
    let closed = vocabulary_of(
        &files
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>(),
    );
    for (relative, text) in files {
        report.files += 1;
        let scanned = scan(text, &closed);
        report.calls_seen += scanned.calls_seen;
        for finding in scanned.findings {
            if finding.auditable {
                *report
                    .sites
                    .entry((
                        relative.clone(),
                        finding.function.clone(),
                        finding.expr.clone(),
                    ))
                    .or_default() += 1;
            } else {
                report.offenders.insert(format!(
                    "{relative}: in `{}`: {} in `{}`",
                    finding.function, finding.expr, finding.call
                ));
            }
        }
        for definition in scanned.definitions {
            if RENDERERS.contains(&definition.name.as_str()) {
                *definitions
                    .entry((relative.clone(), definition.name.clone()))
                    .or_default() += 1;
            }
            let compact: String = definition.returns.split_whitespace().collect();
            if COUNTER_METHODS.contains(&definition.name.as_str())
                && !COUNTER_RETURNS.contains(&compact.as_str())
            {
                report.offenders.insert(format!(
                    "{relative}: `fn {}` in `{}` returns `{compact}`, but the audit trusts `.{}()` to return a number or a flag",
                    definition.name, definition.function, definition.name
                ));
            }
        }
    }
    for ((file, name), count) in &definitions {
        let allowed = SANCTIONED_DEFINITIONS
            .iter()
            .find(|(f, n, _)| f == file && n == name)
            .map_or(0, |(_, _, count)| *count);
        if *count != allowed {
            report.offenders.insert(format!(
                "{file}: {count} definition(s) of the sanctioned renderer `{name}`, SANCTIONED_DEFINITIONS allows {allowed}"
            ));
        }
    }
    for (file, name, allowed) in SANCTIONED_DEFINITIONS {
        if !definitions.contains_key(&(file.to_string(), name.to_string()))
            && files.iter().any(|(f, _)| f == file)
            && *allowed > 0
        {
            report.stale.insert(format!(
                "SANCTIONED_DEFINITIONS: {file}: `{name}` is no longer defined"
            ));
        }
    }
    let mut used = BTreeSet::new();
    for ((file, function, expr), count) in &report.sites {
        let entry = audited
            .iter()
            .find(|(f, g, e, _, _)| f == file && g == function && e == expr);
        match entry {
            Some((.., allowed, _)) if allowed == count => {
                used.insert((file.clone(), function.clone(), expr.clone()));
            }
            Some((.., allowed, _)) => {
                used.insert((file.clone(), function.clone(), expr.clone()));
                report.offenders.insert(format!(
                    "{file}: in `{function}`: `{expr}` is logged {count} time(s), AUDITED covers {allowed}"
                ));
            }
            None => {
                report.offenders.insert(format!(
                    "{file}: in `{function}`: `{expr}` ({count} time(s))"
                ));
            }
        }
    }
    for (file, function, expr, ..) in audited {
        if !used.contains(&(file.to_string(), function.to_string(), expr.to_string())) {
            report
                .stale
                .insert(format!("{file}: in `{function}`: `{expr}`"));
        }
    }
    report
}

/// Every `.rs` under `src` of every linked crate, plus the Cargo rename check.
fn linked_files(root: &Path) -> (Vec<(String, String)>, BTreeSet<String>) {
    let mut crate_dirs: Vec<_> = std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.join("src").is_dir())
        .collect();
    crate_dirs.sort();
    let mut files = Vec::new();
    let mut renames = BTreeSet::new();
    for dir in crate_dirs {
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        if NOT_LINKED.iter().any(|(skipped, _)| *skipped == name) {
            continue;
        }
        if let Ok(manifest) = std::fs::read_to_string(dir.join("Cargo.toml")) {
            for line in manifest.lines() {
                let squeezed: String = line.split_whitespace().collect();
                if LOGGING_CRATES.iter().any(|krate| {
                    squeezed.contains(&format!("package=\"{}\"", krate.replace('_', "-")))
                        || squeezed.contains(&format!("package=\"{krate}\""))
                }) {
                    renames.insert(format!(
                        "{name}/Cargo.toml renames a logging crate: `{}`",
                        line.trim()
                    ));
                }
            }
        }
        let mut found = Vec::new();
        sources(&dir.join("src"), &mut found);
        for file in found {
            let relative = file
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            files.push((relative, std::fs::read_to_string(&file).unwrap()));
        }
    }
    (files, renames)
}

fn audit(root: &Path, audited: &[Audited]) -> Report {
    let (files, renames) = linked_files(root);
    let mut report = audit_files(&files, audited);
    report.offenders.extend(renames);
    report
}

/// Argument expressions that are safe at one site: file, enclosing function (`Type::name` inside
/// an impl), the exact expression text (whitespace removed), how many times that function logs
/// it, and why it is safe. The reason names what the value is: an id T3 assigned, a number, a
/// fixed vocabulary, a message T3 wrote, or a path of a file T3 itself keeps.
const AUDITED: &[Audited] = &[
    (
        r#"t3-config/src/keybindings.rs"#,
        r#"KeybindingsService::sync_defaults_inner"#,
        r#"default.command.0"#,
        1,
        r#"a built-in default keybinding"#,
    ),
    (
        r#"t3-config/src/keybindings.rs"#,
        r#"KeybindingsService::sync_defaults_inner"#,
        r#"default.key.0"#,
        1,
        r#"a built-in default keybinding"#,
    ),
    (
        r#"t3-config/src/keybindings.rs"#,
        r#"KeybindingsService::upsert"#,
        r#"MAX_KEYBINDINGS_COUNT"#,
        1,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-config/src/runtime.rs"#,
        r#"ServerOwner::acquire"#,
        r#"lock_path.display()"#,
        1,
        r#"a path on this machine's own file system; the operator needs it and the cleanup report shows it too"#,
    ),
    (
        r#"t3-device/src/agent.rs"#,
        r#"FileLaunchers::release"#,
        r#"Path::new(launcher).display()"#,
        1,
        r#"the path of the launcher script T3 itself wrote under its state directory (`write_launcher`); the caller passes back the path it was given"#,
    ),
    (
        r#"t3-host/src/storage_cleanup.rs"#,
        r#"refuse_occupied"#,
        r#"occupant"#,
        1,
        r#"the kernel's process name and a path it holds, control characters removed"#,
    ),
    (
        r#"t3-host/src/storage_cleanup.rs"#,
        r#"refuse_occupied"#,
        r#"occupant.pid"#,
        1,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-host/src/storage_cleanup.rs"#,
        r#"refuse_occupied"#,
        r#"own_user"#,
        1,
        r#"process ids and kernel process names"#,
    ),
    (
        r#"t3-host/src/storage_cleanup.rs"#,
        r#"refuse_occupied"#,
        r#"printable(&mount.to_string_lossy())"#,
        1,
        r#"a path on this machine's own file system; the operator needs it and the cleanup report shows it too"#,
    ),
    (
        r#"t3-host/src/storage_cleanup.rs"#,
        r#"refuse_occupied"#,
        r#"printable(&occupant.name)"#,
        1,
        r#"the kernel's process name and a path it holds, control characters removed"#,
    ),
    (
        r#"t3-host/src/storage_cleanup.rs"#,
        r#"refuse_occupied"#,
        r#"scan.namespaces"#,
        1,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-host/src/storage_cleanup.rs"#,
        r#"refuse_occupied"#,
        r#"scan.skipped"#,
        2,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-host/src/storage_cleanup.rs"#,
        r#"walk_stop"#,
        r#"limit"#,
        1,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-host/src/storage_cleanup.rs"#,
        r#"walk_stop"#,
        r#"printable(&path.to_string_lossy())"#,
        1,
        r#"a path on this machine's own file system; the operator needs it and the cleanup report shows it too"#,
    ),
    (
        r#"t3-host/src/storage_cleanup.rs"#,
        r#"walk_stop"#,
        r#"removed"#,
        2,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-mcp/src/transport.rs"#,
        r#"authenticate"#,
        r#"reason"#,
        1,
        r#"a name chosen by T3 code (static text or a closed enum)"#,
    ),
    (
        r#"t3-orchestration/src/adapters/claude.rs"#,
        r#"ClaudeSessionRuntime::launch"#,
        r#"input.thread_id"#,
        1,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-orchestration/src/composition.rs"#,
        r#"OrchestrationRuntime::project_command"#,
        r#"root.display()"#,
        1,
        r#"a path on this machine's own file system; the operator needs it and the cleanup report shows it too"#,
    ),
    (
        r#"t3-orchestration/src/ports/thread_project/pull_request_sync_reactor.rs"#,
        r#"Context::synchronize"#,
        r#"key"#,
        1,
        r#"the pull request host, owner and repository the user linked. Not secret, but a private repository's or an internal forge host's name is visible in OTLP logs; the TypeScript reactor logs the same `key` field (parity, the coordinator's call)"#,
    ),
    (
        r#"t3-orchestration/src/ports/thread_project/pull_request_watch_reactor.rs"#,
        r#"PullRequestWatchReactor::end"#,
        r#"life.ended(reason,date_ms(&self.services.clock.now().0).unwrap_or_default(),self.booted_at)"#,
        1,
        r#"ids, a pull request reference and counters (the TypeScript reactor logs the same fields)"#,
    ),
    (
        r#"t3-orchestration/src/ports/thread_project/pull_request_watch_reactor.rs"#,
        r#"PullRequestWatchReactor::pass"#,
        r#"life.ended("stopped",date_ms(&self.services.clock.now().0).unwrap_or_default(),self.booted_at)"#,
        1,
        r#"ids, a pull request reference and counters (the TypeScript reactor logs the same fields)"#,
    ),
    (
        r#"t3-orchestration/src/runtime/worker.rs"#,
        r#"EffectWorker::run_claim"#,
        r#"skipped.effect_id"#,
        1,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-orchestration/src/runtime/worker.rs"#,
        r#"EffectWorker::run_claim"#,
        r#"skipped.effect_type"#,
        1,
        r#"a name chosen by T3 code (static text or a closed enum)"#,
    ),
    (
        r#"t3-orchestration/src/runtime/worker.rs"#,
        r#"EffectWorker::run_claim"#,
        r#"skipped.summary"#,
        1,
        r#"built by Error::loggable"#,
    ),
    (
        r#"t3-orchestration/src/runtime/worker.rs"#,
        r#"EffectWorker::run_claim"#,
        r#"skipped.thread_id"#,
        1,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-orchestration/src/runtime/worker.rs"#,
        r#"EffectWorker::settle"#,
        r#"row.id"#,
        1,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-preview/src/driver.rs"#,
        r#"PlaywrightDriver::start_with_environment"#,
        r#"count"#,
        1,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-preview/src/installer.rs"#,
        r#"prune_versions"#,
        r#"name"#,
        1,
        r#"a directory name inside T3's own browser install folder"#,
    ),
    (
        r#"t3-project/src/service.rs"#,
        r#"ProjectService::delete"#,
        r#"input.project_id.0"#,
        1,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-provider/src/diagnostics.rs"#,
        r#"record"#,
        r#"Sensitive::new(cause)"#,
        1,
        r#"the Sensitive wrapper prints [REDACTED]"#,
    ),
    (
        r#"t3-provider/src/diagnostics.rs"#,
        r#"record"#,
        r#"source_kind"#,
        1,
        r#"a name chosen by T3 code (static text or a closed enum)"#,
    ),
    (
        r#"t3-scheduler/src/service.rs"#,
        r#"RunGuard::drop"#,
        r#"attempt"#,
        1,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-server/src/adapters/acp_registry.rs"#,
        r#"AcpHost::import_history"#,
        r#"thread.0"#,
        1,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-server/src/adapters/acp_registry.rs"#,
        r#"AcpHost::refresh"#,
        r#"instance.0"#,
        1,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-server/src/adapters/native_providers.rs"#,
        r#"NativeProviders::build"#,
        r#"reason"#,
        1,
        r#"fixed text chosen by T3 code (the call site says paths and environment values stay out of it)"#,
    ),
    (
        r#"t3-server/src/adapters/native_providers.rs"#,
        r#"NativeProviders::build"#,
        r#"spec.instance_id.0"#,
        1,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-server/src/adapters/orchestration.rs"#,
        r#"OrchestrationAdapter::start"#,
        r#"failure.phase"#,
        1,
        r#"a name chosen by T3 code (static text or a closed enum)"#,
    ),
    (
        r#"t3-server/src/adapters/orchestration.rs"#,
        r#"OrchestrationAdapter::start"#,
        r#"failure.thread_id"#,
        1,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-server/src/adapters/orchestration.rs"#,
        r#"bind_project_folders"#,
        r#"missed"#,
        1,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-server/src/adapters/orchestration.rs"#,
        r#"log_lifecycle_failures"#,
        r#"consumer"#,
        1,
        r#"a name chosen by T3 code (static text or a closed enum)"#,
    ),
    (
        r#"t3-server/src/adapters/orchestration.rs"#,
        r#"log_lifecycle_failures"#,
        r#"error"#,
        1,
        r#"a `String` the lifecycle failure buffer built with `.loggable()` when it recorded the failure (composition.rs `lifecycle_failures`)"#,
    ),
    (
        r#"t3-server/src/adapters/persistence.rs"#,
        r#"open"#,
        r#"degradation.cause"#,
        1,
        r#"a `String` the database built from `Error::loggable()` or the I/O kind when the fallback happened (`t3_persistence::Degradation`)"#,
    ),
    (
        r#"t3-server/src/adapters/persistence.rs"#,
        r#"open"#,
        r#"degradation.subsystem"#,
        1,
        r#"a `&'static str` naming the subsystem (`t3_persistence::Degradation`)"#,
    ),
    (
        r#"t3-server/src/adapters/project.rs"#,
        r#"ProjectAdapter::auto_bootstrap"#,
        r#"project.id.0"#,
        1,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-server/src/adapters/project_setup.rs"#,
        r#"ProjectSetupAdapter::run_for_worktree"#,
        r#"started.terminal_id"#,
        1,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-server/src/adapters/pull_requests.rs"#,
        r#"EnvironmentProjects::projects"#,
        r#"error.operation"#,
        1,
        r#"a name chosen by T3 code (static text or a closed enum)"#,
    ),
    (
        r#"t3-server/src/adapters/pull_requests.rs"#,
        r#"EnvironmentProjects::projects"#,
        r#"id.0.as_str()"#,
        1,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-server/src/adapters/scheduled_launch.rs"#,
        r#"launch_failure"#,
        r#"command_id.0"#,
        1,
        r#"a command id T3 assigned (the request's `CommandId`)"#,
    ),
    (
        r#"t3-server/src/handlers/host_leftovers.rs"#,
        r#"scan_error"#,
        r#"operation"#,
        1,
        r#"a name chosen by T3 code (static text or a closed enum)"#,
    ),
    (
        r#"t3-server/src/http/error.rs"#,
        r#"ApiError::internal_because"#,
        r#"trace_id.0"#,
        2,
        r#"an identifier T3 assigned"#,
    ),
    (
        r#"t3-server/src/runtime.rs"#,
        r#"seed_dev_replay_instance"#,
        r#"error"#,
        1,
        r#"a `String` every producing arm built with `.loggable().to_string()` a few lines above"#,
    ),
    (
        r#"t3-server/src/runtime.rs"#,
        r#"start_configured"#,
        r#"rpc_methods_served"#,
        1,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-telemetry/src/logging.rs"#,
        r#"initialize"#,
        r#"warning"#,
        1,
        r#"a sentence from t3-config's `resolve_telemetry`: fixed text and an environment variable's name, never its value (test `telemetry_warnings_never_quote_the_environment_values`); logged after the dispatcher is installed, so it is exported to OTLP logs when an exporter is configured"#,
    ),
    (
        r#"t3-telemetry/src/observability.rs"#,
        r#"HeapSpike::record"#,
        r#"suspects"#,
        1,
        r#"T3 span names and byte counts"#,
    ),
    (
        r#"t3-telemetry/src/observability.rs"#,
        r#"StallMonitor::sample"#,
        r#"duration"#,
        2,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-telemetry/src/observability.rs"#,
        r#"StallMonitor::sample"#,
        r#"readings.cpu_count"#,
        1,
        r#"a number T3 computed"#,
    ),
    (
        r#"t3-telemetry/src/rpc.rs"#,
        r#"request_span"#,
        r#"aggregate(method)"#,
        1,
        r#"a WebSocket method name: a closed, compiled-in static set"#,
    ),
    (
        r#"t3-telemetry/src/rpc.rs"#,
        r#"request_span"#,
        r#"format!("ws.rpc.{method}")"#,
        1,
        r#"a WebSocket method name: a closed, compiled-in static set"#,
    ),
    (
        r#"t3-usage/src/service.rs"#,
        r#"scan"#,
        r#"failed"#,
        1,
        r#"a number T3 computed"#,
    ),
];

#[test]
fn every_log_argument_in_the_servers_crates_is_safe_by_source_or_audited_at_its_site() {
    let report = audit(&crates_root(), AUDITED);
    assert!(
        report.files > 200 && report.calls_seen > 150,
        "{} files, {} calls",
        report.files,
        report.calls_seen
    );
    if std::env::var_os("T3_LOG_AUDIT_TABLE").is_some() {
        for ((file, function, expr), count) in &report.sites {
            println!(
                "    (r#\"{file}\"#, r#\"{function}\"#, r#\"{expr}\"#, {count}, r#\"TODO\"#),"
            );
        }
    }
    assert!(
        report.offenders.is_empty() && report.stale.is_empty(),
        "{} unaudited log arguments (use `.loggable()` for an error, a typed parameter, or add the \
         argument to AUDITED for its function with why it is safe; structural refusals must be \
         fixed in the code):\n{}\n\nAUDITED entries no call uses any more:\n{}",
        report.offenders.len(),
        report
            .offenders
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n"),
        report.stale.iter().cloned().collect::<Vec<_>>().join("\n")
    );
}

/// The refusals for one planted source file, with an `AUDITED` table.
fn refusals(source: &str, audited: &[Audited]) -> Vec<String> {
    let files = [("t3-planted/src/lib.rs".to_owned(), source.to_owned())];
    let report = audit_files(&files, audited);
    report.offenders.into_iter().collect()
}

/// The values of every logging call in `source`, however each is classified.
fn flagged(source: &str) -> Vec<String> {
    scan(source, &vocabulary_of(&[source]))
        .findings
        .into_iter()
        .map(|finding| finding.expr)
        .collect()
}

/// The review's bypasses of the earlier text scan, and the other spellings that scan could not
/// see. Each one must be reported; the sanctioned forms must not.
#[test]
fn the_audit_sees_every_way_to_spell_a_log_call_that_formats_a_value() {
    for (name, source, expected) in [
        (
            "an imported macro",
            "use tracing::warn; fn f() { let error = g(); warn!(%error, \"decode failed\"); }",
            vec!["error"],
        ),
        (
            "a positional argument",
            "fn f() { let error = g(); tracing::warn!(\"decode failed: {}\", error); }",
            vec!["error"],
        ),
        (
            "an inline capture",
            "fn f() { let error = g(); tracing::warn!(\"decode failed: {error:?}\"); }",
            vec!["error"],
        ),
        (
            "a renamed variable",
            "fn f() { let why = g(); tracing::error!(cause = ?why, \"x\"); }",
            vec!["why"],
        ),
        (
            "a macro inside select!",
            "async fn f() { tokio::select! { r = a => { if let Err(e) = r { warn!(\"failed: {}\", e); } } } }",
            vec!["e"],
        ),
        (
            "a stringified error",
            "fn f() { let error = g(); tracing::warn!(\"failed: {}\", error.to_string()); }",
            vec!["error.to_string()"],
        ),
        (
            "a stored field",
            "fn f() { let row = g(); tracing::info!(label = %row.label, \"seen\"); }",
            vec!["row.label"],
        ),
        (
            "an event! call with a target",
            "fn f() { let v = g(); tracing::event!(target: \"x\", Level::WARN, value = %v, \"seen\"); }",
            vec!["v"],
        ),
        (
            "a span field",
            "fn f() { let title = g(); let _ = tracing::info_span!(\"op\", title = %title); }",
            vec!["title"],
        ),
        (
            "a macro in a nested closure",
            "fn f() { run(|| async move { tracing::debug!(\"x {}\", payload); }); }",
            vec!["payload"],
        ),
        (
            "a kind method on a holder of user text",
            "fn f() { let holder = g(); tracing::warn!(value = ?holder.kind(), \"x\"); }",
            vec!["holder.kind()"],
        ),
        (
            "log::log!",
            "fn f() { let secret = g(); log::log!(log::Level::Warn, \"{}\", secret); }",
            vec!["secret"],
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
            "fn f(v: V) { tracing::warn!(n = v.len(), empty = v.is_empty(), \"x\"); }",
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
        (
            "an unaliased event with a path level",
            "fn f() { tracing::event!(tracing::Level::WARN, \"literal\"); log::log!(log::Level::Warn, \"literal\"); }",
        ),
        (
            "numbers, flags and comparisons",
            "fn f(a: u64) { let b = g(); tracing::info!(n = a as u64, big = b > 3, ratio = (b as f64 / 2.0).round() as u64, \"x\"); }",
        ),
        (
            "parameters that cannot carry text",
            "enum Phase { Boot, Run } string_id!(ThreadId); fn f(n: u64, op: &'static str, id: &ThreadId, phase: Phase, took: Duration, why: &dyn LogSafe, p: &Path) { tracing::info!(n, op, %id, ?phase, ?took, %why, path = %p.display(), \"x\"); }",
        ),
        (
            "instrument with skip_all and a safe field",
            "#[tracing::instrument(name = \"x\", skip_all, fields(n = 3))] fn f() {}",
        ),
        (
            "a transparent variant over a domain error, and a fixed wrapper",
            "enum E { #[error(transparent)] Persistence(#[from] t3_persistence::Error), #[error(\"{0}\")] Json(#[from] serde_json::Error) }",
        ),
        (
            "log text built by a loggable",
            "impl E { fn loggable(&self) -> LogText { LogText::new(String::from(\"kind\")) } }",
        ),
        (
            "a record that is not a span's",
            "fn f() { self.record(&input, status, files); store.record(card); }",
        ),
    ] {
        assert_eq!(flagged(source), Vec::<String>::new(), "{name}");
    }
}

/// The Round 3 review's vectors, and every other spelling the audit refuses outright. Each seeded
/// violation must fail the audit even when the table lists the same expression in the file.
#[test]
fn every_bypass_the_review_found_fails_the_audit() {
    // The old table listed `tag` for the whole file; it must not excuse a helper's parameter.
    let reviewers_whole_file_entries: &[Audited] =
        &[("t3-planted/src/lib.rs", "report_defect", "tag", 1, "x")];
    let mut missed = Vec::new();
    for (name, source, expected) in [
        (
            "a helper that logs its argument",
            "pub fn report_defect(tag: &str) { tracing::error!(error_tag = tag, \"Unhandled defect\"); }",
            "parameter `tag: & str`",
        ),
        (
            "a helper that logs its owned argument through as_str",
            "pub fn report_defect(tag: String) { tracing::error!(error_tag = tag.as_str(), \"Unhandled defect\"); }",
            "parameter `tag: String`",
        ),
        (
            "a local function with a sanctioned name",
            "fn error_kind(s: &str) -> &str { s } fn f(s: &'static str) { tracing::warn!(\"x {}\", error_kind(s)); }",
            "definition(s) of the sanctioned renderer `error_kind`",
        ),
        (
            "a local loggable method",
            "impl H { fn loggable(&self) -> String { self.0.clone() } }",
            "definition(s) of the sanctioned renderer `loggable`",
        ),
        (
            "a counter that returns text",
            "impl H { fn len(&self) -> &str { &self.0 } }",
            "returns `&str`",
        ),
        (
            "a closure that shadows a renderer",
            "fn f(s: &str) { let task_failure = |t: &str| t.to_owned(); tracing::warn!(\"{}\", task_failure(s)); }",
            "shadows the renderer",
        ),
        (
            "a renamed event macro",
            "use tracing::event as emit; fn f() { let secret = g(); emit!(tracing::Level::WARN, \"{secret}\"); }",
            "a rename of a logging crate or macro",
        ),
        (
            "a renamed level macro in a group",
            "use tracing::{info, warn as w};",
            "a rename of a logging crate or macro",
        ),
        (
            "a renamed tracing crate",
            "use tracing as t; fn f() { let secret = g(); t::warn!(\"{}\", secret); }",
            "a rename of a logging crate or macro",
        ),
        (
            "a renamed log crate",
            "extern crate log as l;",
            "a rename of a logging crate or macro",
        ),
        (
            "instrument without skip_all",
            "#[tracing::instrument] fn f(leaked: &str) {}",
            "without skip_all",
        ),
        (
            "instrument with a bare attribute",
            "use tracing::instrument; #[instrument] fn f(leaked: &str) {}",
            "without skip_all",
        ),
        (
            "instrument with skip instead of skip_all",
            "#[tracing::instrument(skip(a))] fn f(a: u8, leaked: &str) {}",
            "without skip_all",
        ),
        (
            "instrument that records the error",
            "#[tracing::instrument(skip_all, err)] fn f() -> Result<(), E> { Ok(()) }",
            "logs a result",
        ),
        (
            "instrument that records the return value",
            "#[tracing::instrument(skip_all, ret)] fn f() -> String { String::new() }",
            "logs a result",
        ),
        (
            "an instrument field",
            "#[tracing::instrument(skip_all, fields(leaked = %secret))] fn f() { let secret = 1; }",
            "`secret`",
        ),
        (
            "a span record",
            "fn f() { let secret = g(); let s = tracing::info_span!(\"op\", leaked = \"\"); s.record(\"leaked\", secret); }",
            "`secret`",
        ),
        (
            "a record on the current span",
            "fn f() { let secret = g(); tracing::Span::current().record(\"leaked\", &secret); }",
            "`secret`",
        ),
        (
            "record_all and set_attribute",
            "fn f(span: Span) { span.record_all(&values); span.set_attribute(\"k\", v); }",
            "span method",
        ),
        (
            "a debug-formatted receiver of a kind method",
            "fn f() { let holder = g(); tracing::warn!(value = ?holder.kind(), \"x\"); }",
            "`holder.kind()`",
        ),
        (
            "log::log!",
            "fn f() { let secret = g(); log::log!(log::Level::Warn, \"{}\", secret); }",
            "`secret`",
        ),
        (
            "a transparent variant over a leaf error",
            "enum E { #[error(transparent)] Json(#[from] serde_json::Error), #[error(transparent)] Io(#[from] std::io::Error) }",
            "hides it from loggable()",
        ),
        (
            "a transparent variant over a boxed leaf",
            "enum E { #[error(transparent)] Json(#[from] Box<serde_json::Error>) }",
            "hides it from loggable()",
        ),
        (
            "log text built outside a loggable",
            "fn describe(raw: &str) -> LogText { LogText::new(raw.to_owned()) }",
            "LogText::new outside a `loggable()`",
        ),
        (
            "a macro_rules wrapper",
            "macro_rules! shout { ($($t:tt)*) => { tracing::warn!($($t)*) }; }",
            "wraps a logging macro",
        ),
    ] {
        let found = refusals(source, reviewers_whole_file_entries);
        if !found.iter().any(|offender| offender.contains(expected)) {
            missed.push(format!("{name}: expected `{expected}`, got {found:?}"));
        }
    }
    assert!(missed.is_empty(), "not refused: {missed:#?}");
}

/// A table entry covers one function and a number of uses, not a file.
#[test]
fn an_audited_entry_is_bound_to_its_function_and_its_count() {
    let table: &[Audited] = &[(
        "t3-planted/src/lib.rs",
        "a",
        "error",
        1,
        "built by .loggable()",
    )];
    let one = "fn a() { let error = g(); warn!(\"{}\", error); }";
    assert_eq!(refusals(one, table), Vec::<String>::new());
    // The same name in another function of the same file.
    let other = "fn a() { let error = g(); warn!(\"{}\", error); } \
                 fn b() { let error = g(); warn!(\"{}\", error); }";
    let found = refusals(other, table);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("in `b`"), "{found:?}");
    // A second use in the audited function.
    let twice = "fn a() { let error = g(); warn!(\"{}\", error); warn!(\"again {error}\"); }";
    let found = refusals(twice, table);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].contains("2 time(s), AUDITED covers 1"),
        "{found:?}"
    );
    // A method of an impl is named by its type.
    let method = "impl Reactor { fn a(&self) { let error = g(); warn!(\"{}\", error); } }";
    let found = refusals(method, table);
    assert!(found[0].contains("in `Reactor::a`"), "{found:?}");
}

#[test]
fn a_parameter_is_safe_by_its_declared_type() {
    let closed: BTreeSet<String> = ["ThreadId", "CommandId", "ServiceError"]
        .iter()
        .map(|name| name.to_string())
        .collect();
    for ty in [
        "u64",
        "& u32",
        "ServiceError",
        "bool",
        "& 'static str",
        "ThreadId",
        "& ThreadId",
        "Option < & CommandId >",
        "std :: time :: Duration",
        "& Path",
        "PathBuf",
        "& dyn LogSafe",
        "impl LogSafe",
        "LoggableError < '_ >",
    ] {
        assert!(safe_parameter_type(ty, &closed), "{ty}");
    }
    for ty in [
        "& str",
        "String",
        "& String",
        "Option < String >",
        "& dyn std :: error :: Error",
        "E",
        "Vec < String >",
        "& 'a str",
        "serde_json :: Value",
        "Phase",
    ] {
        assert!(!safe_parameter_type(ty, &closed), "{ty}");
    }
}

/// The whole-directory walk, on a planted crate: the bypass the review used (an imported macro
/// and a positional argument in a `.rs` file under `src`) fails the audit, and a Cargo rename of
/// the logging crates is found.
#[test]
fn a_planted_file_with_the_reviewers_two_bypasses_fails_the_audit() {
    let root = tempfile::tempdir().unwrap();
    let krate = root.path().join("t3-planted");
    let src = krate.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("lib.rs"),
        "use tracing::warn;\n\
         pub fn a(error: std::io::Error) { tracing::warn!(\"decode failed: {}\", error); }\n\
         pub fn b(error: std::io::Error) { warn!(%error, \"decode failed\"); }\n\
         pub fn c(error: std::io::Error) { warn!(error = %error.loggable(), \"fine\"); }\n",
    )
    .unwrap();
    let report = audit(root.path(), &[]);
    assert_eq!(
        (report.files, report.calls_seen, report.stale.len()),
        (1, 3, 0)
    );
    assert_eq!(report.offenders.len(), 2, "{:?}", report.offenders);
    assert!(
        report
            .offenders
            .iter()
            .all(|o| o.contains("parameter `error"))
    );
    // An entry that lists a call nobody makes is reported, so the table cannot rot.
    let stale = audit(
        root.path(),
        &[("t3-planted/src/lib.rs", "gone", "gone", 1, "x")],
    );
    assert_eq!(stale.stale.len(), 1);
    std::fs::write(
        krate.join("Cargo.toml"),
        "[dependencies]\nemit = { package = \"tracing\", version = \"0.1\" }\n",
    )
    .unwrap();
    let renamed = audit(root.path(), &[]);
    assert!(
        renamed
            .offenders
            .iter()
            .any(|o| o.contains("renames a logging crate")),
        "{:?}",
        renamed.offenders
    );
}
