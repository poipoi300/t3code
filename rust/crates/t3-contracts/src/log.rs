//! The logging macros every server crate uses instead of `tracing`'s.
//!
//! ```text
//! use t3_contracts::log;
//! log::warn!(error = error.loggable(), path = path.display(), "Failed to read the runtime state");
//! ```
//!
//! Log lines reach stderr, files and, when configured, an OTLP exporter, and the telemetry layer
//! only scrubs credential-shaped text. So the macros take
//!
//! - `name = value` fields, where `value` must be [`LogSafe`](crate::log_safe::LogSafe): a number,
//!   a flag, a `&'static str`, a typed id, a path, or a rendering a `loggable()` built (the
//!   compiler refuses a `String`, a borrowed `&str`, an error's `Display` and a `Debug`), and
//! - one string literal as the message. It is recorded verbatim: `{name}` is not a capture and
//!   there are no format arguments, so no value reaches the line except through a field.
//!
//! The server's crates have no `tracing` or `log` dependency, so rustc refuses a raw macro there.
//! That also ends the spellings a token scan cannot follow: a renamed or re-exported import,
//! `cfg_attr(.., instrument)`, a `Span` passed as a parameter. `t3-telemetry`, the sink that
//! installs the layers, is the one crate that keeps raw `tracing`; its `log_audit` pins every
//! manifest and every raw call. (Clippy's ban on named macros was tried and dropped: clippy also
//! checks the expansion of these macros, and an `allow` cannot be placed inside it.)
//!
//! A number or a flag is recorded with its type (a numeric or boolean attribute in the log file
//! and in OTLP), everything else as its text.
//!
//! ## What does not compile
//!
//! The line every case below is a small change to:
//!
//! ```
//! fn f(id: u64, took: &std::time::Duration, secret: &str) {
//!     t3_contracts::log::warn!(id = id, millis = took.as_millis(), len = secret.len(), "x {y}");
//!     let _span = t3_contracts::log::info_span!("work", id = id);
//! }
//! ```
//!
//! A local that shadows a safe parameter:
//!
//! ```compile_fail,E0277
//! fn f(id: u64, secret: &str) {
//!     let id = format!("{id} {secret}");
//!     t3_contracts::log::warn!(id = id, "x");
//! }
//! ```
//!
//! An `if let` binding that shadows one:
//!
//! ```compile_fail,E0277
//! fn f(id: u64, value: Result<(), String>) {
//!     if let Err(id) = value {
//!         t3_contracts::log::error!(id = id, "x");
//!     }
//! }
//! ```
//!
//! A closure parameter that shadows one:
//!
//! ```compile_fail,E0277
//! fn f(id: u64, items: &[String]) {
//!     items.iter().for_each(|id| t3_contracts::log::info!(id = id, "x"));
//! }
//! ```
//!
//! A span field. A borrowed `&str` is not `'static`, so the borrow checker refuses it:
//!
//! ```compile_fail,E0521
//! fn f(id: u64, secret: &str) {
//!     let id = secret;
//!     let _span = t3_contracts::log::info_span!("work", id = id);
//! }
//! ```
//!
//! A helper that logs a `&str` argument, which a scan of the helper could not judge by its callers:
//!
//! ```compile_fail,E0521
//! fn f(name: &str) {
//!     t3_contracts::log::warn!(name = name, "x");
//! }
//! ```
//!
//! A `Result` whose error quotes what it rejected, however its type is spelled:
//!
//! ```compile_fail,E0277
//! fn f(value: serde_json::Result<bool>) {
//!     t3_contracts::log::warn!(value = value, "x");
//! }
//! ```
//!
//! ```compile_fail,E0277
//! fn f(value: std::io::Result<usize>) {
//!     t3_contracts::log::warn!(value = value, "x");
//! }
//! ```
//!
//! A `Result` that mentions a safe type:
//!
//! ```compile_fail,E0277
//! fn f(value: Result<String, t3_contracts::log_safe::LogText>) {
//!     t3_contracts::log::warn!(value = value, "x");
//! }
//! ```
//!
//! A generic wrapper, or any type with a `Display` of its own, whatever it is called:
//!
//! ```compile_fail,E0277
//! struct Slot<T>(T, String);
//! impl<T> std::fmt::Display for Slot<T> {
//!     fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.1) }
//! }
//! fn f(slot: &Slot<u8>) {
//!     t3_contracts::log::warn!(slot = slot, "x");
//! }
//! ```
//!
//! A tuple struct named like a renderer:
//!
//! ```compile_fail,E0277
//! #[allow(non_camel_case_types)]
//! struct error_kind(String);
//! fn f(secret: String) {
//!     t3_contracts::log::warn!(kind = error_kind(secret), "x");
//! }
//! ```
//!
//! A `!` that is not boolean negation:
//!
//! ```compile_fail,E0277
//! struct Holder(String);
//! impl std::ops::Not for Holder {
//!     type Output = String;
//!     fn not(self) -> String { self.0 }
//! }
//! fn f(holder: Holder) {
//!     t3_contracts::log::warn!(value = !holder, "x");
//! }
//! ```
//!
//! `tracing`'s `%` and `?` field shorthands, and format arguments in the message:
//!
//! ```compile_fail
//! fn f(secret: &str) { t3_contracts::log::warn!(%secret, "x"); }
//! ```
//!
//! ```compile_fail
//! fn f(secret: &str) { t3_contracts::log::warn!(?secret, "x"); }
//! ```
//!
//! ```compile_fail
//! fn f(secret: &str) { t3_contracts::log::warn!("x {}", secret); }
//! ```

use crate::log_safe::{LogSafe, Safe, Scalar};

/// Re-exported so a crate that logs needs no `tracing` dependency.
#[doc(hidden)]
pub use tracing as __tracing;

/// What the macros record for one field: the number or flag itself, otherwise the value's text.
#[doc(hidden)]
pub fn __value<'a, T: LogSafe + 'a>(value: T) -> Box<dyn tracing::field::Value + 'a> {
    match value.scalar() {
        Some(Scalar::U64(n)) => Box::new(n),
        Some(Scalar::I64(n)) => Box::new(n),
        Some(Scalar::U128(n)) => Box::new(n),
        Some(Scalar::I128(n)) => Box::new(n),
        Some(Scalar::F64(n)) => Box::new(n),
        Some(Scalar::Bool(flag)) => Box::new(flag),
        None => Box::new(tracing::field::display(Safe(value))),
    }
}

#[doc(hidden)]
#[macro_export]
macro_rules! __t3_log_event {
    ($level:ident, $($name:ident = $value:expr,)* $message:literal $(,)?) => {
        $crate::log::__tracing::$level!(
            $($name = $crate::log::__value($value),)*
            "{}",
            $message
        )
    };
}

/// `trace!(name = value, ..., "message")`; see the [module](self) for what a value may be.
#[macro_export]
macro_rules! __t3_trace {
    ($($tt:tt)*) => { $crate::__t3_log_event!(trace, $($tt)*) };
}
/// `debug!(name = value, ..., "message")`.
#[macro_export]
macro_rules! __t3_debug {
    ($($tt:tt)*) => { $crate::__t3_log_event!(debug, $($tt)*) };
}
/// `info!(name = value, ..., "message")`.
#[macro_export]
macro_rules! __t3_info {
    ($($tt:tt)*) => { $crate::__t3_log_event!(info, $($tt)*) };
}
/// `warn!(name = value, ..., "message")`.
#[macro_export]
macro_rules! __t3_warn {
    ($($tt:tt)*) => { $crate::__t3_log_event!(warn, $($tt)*) };
}
/// `error!(name = value, ..., "message")`.
#[macro_export]
macro_rules! __t3_error {
    ($($tt:tt)*) => { $crate::__t3_log_event!(error, $($tt)*) };
}

pub use crate::{
    __t3_debug as debug, __t3_error as error, __t3_info as info, __t3_trace as trace,
    __t3_warn as warn,
};

/// What [`info_span!`](self::info_span) returns. It is a wrapper so that a caller cannot `record`
/// a value on the span afterwards: `tracing::Span::record` takes any value, and it can be called on
/// an inferred type without naming `tracing`.
///
/// ```compile_fail,E0599
/// t3_contracts::log::info_span!("work", id = 1_u64).record("id", "stored text");
/// ```
pub struct LogSpan(tracing::Span);

impl LogSpan {
    #[doc(hidden)]
    pub fn __new(span: tracing::Span) -> Self {
        Self(span)
    }

    /// Runs `work` inside the span.
    pub fn in_scope<T>(&self, work: impl FnOnce() -> T) -> T {
        self.0.in_scope(work)
    }
}

/// An `info` span named by a literal, for work an OTLP trace should show. Fields follow the same
/// rule as the event macros.
#[macro_export]
macro_rules! __t3_info_span {
    ($name:literal $(, $field:ident = $value:expr)* $(,)?) => {
        $crate::log::LogSpan::__new($crate::log::__tracing::info_span!(
            $name
            $(, $field = $crate::log::__value($value))*
        ))
    };
}
pub use crate::__t3_info_span as info_span;
