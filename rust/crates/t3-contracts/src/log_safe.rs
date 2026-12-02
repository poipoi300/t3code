//! The only way an error reaches a log line.
//!
//! Log lines reach stderr, files and, when configured, an OTLP exporter, and the telemetry layer
//! only scrubs credential-shaped text. An error's own `Display` can quote stored or user content:
//! a Serde error repeats the value it rejected (`invalid type: string "..."`), and many `detail`
//! strings wrap another error's text. [`LogError::loggable`] renders an error as its type, plus the
//! JSON category and position or the I/O kind found in its source chain, and never its text. A
//! crate with richer, vetted wording (for example `t3_orchestration::Error::loggable`) shadows
//! this method with an inherent one.
//!
//! A value that is already redacted travels as a [`LogSafe`] (a [`LoggableError`] or a [`LogText`]
//! an inherent `loggable()` built), so an API that logs on a caller's behalf, such as the HTTP
//! 500 path, takes `&dyn LogSafe` and cannot be handed raw error text.
//!
//! # Logging goes through [`crate::log`]
//!
//! A server crate does not call `tracing` or `log` macros: it has no such dependency.
//! [`crate::log`] has the same five macros, and every field value must be [`LogSafe`], so a
//! `String`, a `&str` that is not `'static`, an error's `Display` or a `Debug` rendering does not
//! compile. [`LogSafe`] is sealed: only this module implements it, for the types listed below.
//! Everything else gets in through `loggable()` (a [`LoggableError`] or a [`LogText`]) or
//! [`LogTag::log_tag`].
//!
//! `t3-telemetry`'s `log_audit` test pins what is left: no `impl LogSafe` outside this file,
//! `LogText::new` only inside a listed function, no `tracing` or `log` dependency in a crate that
//! is not listed there with a reason, no `leak` that would fake a `&'static str`, and every raw
//! `tracing` call in the crates that are listed.

use std::{any::type_name, error::Error, fmt};

mod sealed {
    /// The seal: this module is private, so no other crate can name `Sealed`, and a `LogSafe`
    /// impl needs it.
    pub trait Sealed {}
}
use sealed::Sealed;

/// Renders an error for a log line. Implemented for every error type.
pub trait LogError {
    fn loggable(&self) -> LoggableError<'_>;
}

impl<E: Error + 'static> LogError for E {
    fn loggable(&self) -> LoggableError<'_> {
        LoggableError {
            error: self,
            type_name: type_name::<E>(),
        }
    }
}

impl LogError for dyn Error + Send + Sync + 'static {
    fn loggable(&self) -> LoggableError<'_> {
        LoggableError {
            error: self,
            type_name: "dyn Error",
        }
    }
}

impl LogError for dyn Error + 'static {
    fn loggable(&self) -> LoggableError<'_> {
        LoggableError {
            error: self,
            type_name: "dyn Error",
        }
    }
}

pub struct LoggableError<'a> {
    error: &'a (dyn Error + 'static),
    type_name: &'static str,
}

/// A value that is safe to put in a log line: a number, a flag, a `&'static str`, an identifier T3
/// assigned, a path, or text a `loggable()` built from kinds, codes, counts and positions, never
/// stored, provider or user text.
///
/// **Sealed.** The supertrait is in a private module, so only this module can implement it; a
/// crate that needs its own type logged gives it a `loggable()` returning a [`LogText`], or a
/// [`LogTag::log_tag`] naming each variant. Only a sanctioned `loggable()` may call
/// [`LogText::new`] (`log_audit` refuses it anywhere else).
///
/// ```compile_fail,E0277
/// struct Mine;
/// impl t3_contracts::log_safe::LogSafe for Mine {
///     fn fmt_safe(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { Ok(()) }
/// }
/// ```
///
/// ```compile_fail,E0599
/// // Not `Display`: `%value` cannot render a `LogSafe` value outside `t3_contracts::log`.
/// fn show(v: &dyn t3_contracts::log_safe::LogSafe) -> String { v.to_string() }
/// ```
pub trait LogSafe: Sealed {
    /// What the log line prints.
    fn fmt_safe(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;

    /// The value itself when it is a number or a flag, so that the log file and an exporter keep
    /// its type; `None` records [`Self::fmt_safe`]'s text.
    #[doc(hidden)]
    fn scalar(&self) -> Option<Scalar> {
        None
    }
}

/// A number or a flag, as a log layer records it.
#[doc(hidden)]
#[derive(Clone, Copy)]
pub enum Scalar {
    U64(u64),
    I64(i64),
    U128(u128),
    I128(i128),
    F64(f64),
    Bool(bool),
}

/// The `Display` of a [`LogSafe`] value, which is how a log macro records it.
pub struct Safe<T>(pub T);

impl<T: LogSafe> fmt::Display for Safe<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt_safe(f)
    }
}

impl<T: LogSafe + ?Sized> Sealed for &T {}
impl<T: LogSafe + ?Sized> LogSafe for &T {
    fn fmt_safe(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (**self).fmt_safe(f)
    }
    fn scalar(&self) -> Option<Scalar> {
        (**self).scalar()
    }
}

/// An optional value: the value, or `-`.
impl<T: LogSafe> Sealed for Option<T> {}
impl<T: LogSafe> LogSafe for Option<T> {
    fn fmt_safe(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Some(value) => value.fmt_safe(f),
            None => f.write_str("-"),
        }
    }
    fn scalar(&self) -> Option<Scalar> {
        self.as_ref().and_then(LogSafe::scalar)
    }
}

/// A `&'static str` is a literal or a table entry compiled into the program: it cannot hold text
/// that was read at run time. (`leak` can make one from a `String`, so `log_audit` refuses it in
/// the server's crates.)
impl Sealed for &'static str {}
impl LogSafe for &'static str {
    fn fmt_safe(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self)
    }
}

macro_rules! safe_scalars {
    ($($variant:ident($wide:ty): $($ty:ty),+;)+) => {$($(
        impl Sealed for $ty {}
        impl LogSafe for $ty {
            fn fmt_safe(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(self, f)
            }
            fn scalar(&self) -> Option<Scalar> {
                // Lossless: every listed type fits the wider one (`usize` and `isize` are at
                // most 64 bits on the platforms T3 builds for).
                Some(Scalar::$variant(*self as $wide))
            }
        }
    )+)+};
}
safe_scalars! {
    U64(u64): u8, u16, u32, u64, usize;
    I64(i64): i8, i16, i32, i64, isize;
    U128(u128): u128;
    I128(i128): i128;
    F64(f64): f32, f64;
    Bool(bool): bool;
}

/// A path T3 or the operator chose, on this machine's own file system (a state directory, a
/// checkout, a lock file); the operator needs it to find the file. **Not checked:** any `str` can
/// be made into a path, so `Path::new(text).display()` compiles. Wrapping stored or user text in a
/// path to log it is wrong; review is the only guard.
impl Sealed for std::path::Display<'_> {}
impl LogSafe for std::path::Display<'_> {
    fn fmt_safe(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Identifiers T3 or its clients assign (raw thread ids stay in logs: the TypeScript server logs
/// them too). Each is a `string_id!` newtype; adding one here is a review decision.
macro_rules! safe_ids {
    ($($ty:ty),+ $(,)?) => {$(
        impl Sealed for $ty {}
        impl LogSafe for $ty {
            fn fmt_safe(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    )+};
}
// These types carry protocol IDs at logging sites. Wrapping arbitrary text in an ID
// does not make that text safe to log.
safe_ids!(
    crate::base_schemas::ThreadId,
    crate::base_schemas::ProjectId,
    crate::base_schemas::CommandId,
    crate::base_schemas::EventId,
    crate::base_schemas::TurnId,
    crate::base_schemas::ProviderSessionId,
    crate::provider_instance::ProviderInstanceId,
);

/// A value that names itself with a fixed phrase per variant: a closed enum, a reason, a phase.
/// The return type is the guarantee (a `&'static str` holds no run-time text), so any crate may
/// implement it; write an exhaustive `match`, so a new variant must be named.
pub trait LogTag {
    fn log_tag(&self) -> &'static str;
}

impl LoggableError<'_> {
    /// The rendering as an owned [`LogText`], for a value that outlives the error it describes.
    pub fn to_text(&self) -> LogText {
        LogText(self.to_string())
    }
}

impl LogSafe for LoggableError<'_> {
    fn fmt_safe(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
impl Sealed for LoggableError<'_> {}

/// The owned rendering an inherent `loggable()` returns when its facts are computed, not borrowed.
///
/// `Debug` prints the text it holds, which is already safe; the log macros only take `name = value`
/// fields, so `Debug` never decides what a log line says.
#[derive(Clone, PartialEq, Eq)]
pub struct LogText(String);

impl fmt::Debug for LogText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LogText({:?})", self.0)
    }
}

impl LogText {
    /// The one door by which a run-time `String` becomes [`LogSafe`]. `log_audit` refuses it
    /// anywhere but inside a sanctioned `loggable()` definition.
    pub fn new(text: String) -> Self {
        Self(text)
    }

    /// A fixed phrase: no audit needed.
    pub fn from_static(text: &'static str) -> Self {
        Self(text.to_owned())
    }
}

impl fmt::Display for LogText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Sealed for LogText {}
impl LogSafe for LogText {
    fn fmt_safe(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What the source chain says without quoting anything: the JSON category and position, or the
/// I/O kind, of the first error in it that has one.
///
/// `Box<E>` implements `Error` by delegating `source()` to `E`'s, which skips `E` itself, so a
/// boxed leaf is matched as `Box<E>` here. A `#[error(transparent)]` variant has the same blind
/// spot (its `source()` is the payload's `source()`), and a leaf payload there cannot be matched
/// at all: give such a variant `#[error("{0}")]` with `#[from]`, which prints the same text and
/// keeps the payload in the chain.
pub fn chain_fact(error: &(dyn Error + 'static)) -> Option<String> {
    let mut current = Some(error);
    while let Some(error) = current {
        if let Some(json) = error
            .downcast_ref::<serde_json::Error>()
            .or_else(|| error.downcast_ref::<Box<serde_json::Error>>().map(|b| &**b))
        {
            return Some(json_fact(json));
        }
        if let Some(io) = error
            .downcast_ref::<std::io::Error>()
            .or_else(|| error.downcast_ref::<Box<std::io::Error>>().map(|b| &**b))
        {
            return Some(io_fact(io));
        }
        current = error.source();
    }
    None
}

/// `I/O error (entity not found)`: the kind, never the message, which can quote a path.
pub fn io_fact(error: &std::io::Error) -> String {
    format!("I/O error ({})", error.kind())
}

/// How a background task ended badly, without the panic message: a panic's text is whatever the
/// panicking code formatted, which can quote a stored value. Pass `JoinError::is_panic()`.
pub fn task_failure(panicked: bool) -> &'static str {
    if panicked {
        "the task panicked"
    } else {
        "the task was cancelled"
    }
}

/// `JSON data error`, or `JSON syntax error at line 2 column 3`. `from_value` has no text to
/// point into and reports line 0, so no position is printed for it.
pub fn json_fact(error: &serde_json::Error) -> String {
    use serde_json::error::Category;
    let category = match error.classify() {
        Category::Io => "read",
        Category::Syntax => "syntax",
        Category::Data => "data",
        Category::Eof => "end-of-input",
    };
    if error.line() > 0 {
        format!(
            "JSON {category} error at line {} column {}",
            error.line(),
            error.column()
        )
    } else {
        format!("JSON {category} error")
    }
}

impl fmt::Display for LoggableError<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `Box<E>` is `E` for a reader of a log line.
        let name = self
            .type_name
            .strip_prefix("alloc::boxed::Box<")
            .and_then(|inner| inner.strip_suffix('>'))
            .unwrap_or(self.type_name);
        f.write_str(name)?;
        match chain_fact(self.error) {
            Some(fact) => write!(f, ": {fact}"),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STORED: &str = "a harmless example sentence";

    #[derive(Debug)]
    enum Wrapped {
        Json(serde_json::Error),
        Text(String),
    }
    impl From<serde_json::Error> for Wrapped {
        fn from(error: serde_json::Error) -> Self {
            Self::Json(error)
        }
    }
    impl fmt::Display for Wrapped {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Json(error) => error.fmt(f),
                Self::Text(text) => write!(f, "failed on {text}"),
            }
        }
    }
    impl Error for Wrapped {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::Json(error) => Some(error),
                Self::Text(_) => None,
            }
        }
    }

    #[test]
    fn an_error_logs_its_type_and_the_json_or_io_fact_in_its_chain_never_its_text() {
        let json = serde_json::from_value::<bool>(serde_json::json!(STORED)).unwrap_err();
        assert!(json.to_string().contains(STORED));
        let wrapped = Wrapped::from(json);
        let text = wrapped.loggable().to_string();
        assert!(text.ends_with("Wrapped: JSON data error"), "{text}");
        assert!(!text.contains(STORED));
        let text = Wrapped::Text(STORED.into()).loggable().to_string();
        assert!(text.ends_with("Wrapped"), "{text}");
        assert!(!text.contains(STORED));
        let io = std::io::Error::other(STORED);
        let text = io.loggable().to_string();
        assert!(text.ends_with("Error: I/O error (other error)"), "{text}");
    }

    #[test]
    fn a_trait_object_error_is_logged_the_same_way() {
        let boxed: Box<dyn Error + Send + Sync> = Box::new(std::io::Error::other(STORED));
        let text = (*boxed).loggable().to_string();
        assert_eq!(text, "dyn Error: I/O error (other error)");
    }

    #[test]
    fn a_syntax_error_reports_its_position() {
        let syntax = serde_json::from_str::<serde_json::Value>("{\n  oops").unwrap_err();
        assert_eq!(json_fact(&syntax), "JSON syntax error at line 2 column 3");
    }

    /// A holder whose `source()` is a boxed leaf, as `thiserror` generates for a `Box<E>` field.
    #[derive(Debug)]
    struct BoxedLeaf(Box<dyn Error + Send + Sync>);
    impl fmt::Display for BoxedLeaf {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("boxed")
        }
    }
    impl Error for BoxedLeaf {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            Some(&*self.0)
        }
    }
    #[derive(Debug)]
    struct SizedBox(Box<serde_json::Error>);
    impl fmt::Display for SizedBox {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("sized")
        }
    }
    impl Error for SizedBox {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            Some(&self.0)
        }
    }

    /// `<Box<E> as Error>::source` is `E`'s source, which skips `E`: a boxed leaf is matched as
    /// `Box<E>` itself, directly and as a source, and its type prints without the box.
    #[test]
    fn a_boxed_leaf_keeps_its_fact_directly_and_as_a_source() {
        let syntax = || serde_json::from_str::<serde_json::Value>("{\n  oops").unwrap_err();
        assert_eq!(
            Box::new(syntax()).loggable().to_string(),
            "serde_json::error::Error: JSON syntax error at line 2 column 3"
        );
        let boxed_io = Box::new(std::io::Error::other(STORED))
            .loggable()
            .to_string();
        assert!(
            boxed_io.ends_with("Error: I/O error (other error)"),
            "{boxed_io}"
        );
        assert!(!boxed_io.contains("Box"), "{boxed_io}");
        let text = SizedBox(Box::new(syntax())).loggable().to_string();
        assert!(
            text.ends_with("SizedBox: JSON syntax error at line 2 column 3"),
            "{text}"
        );
        let text = BoxedLeaf(Box::new(std::io::Error::other(STORED)))
            .loggable()
            .to_string();
        assert!(
            text.ends_with("BoxedLeaf: I/O error (other error)"),
            "{text}"
        );
        assert!(!text.contains(STORED));
        // A boxed trait object that holds a wrapper whose source is the leaf.
        let boxed: Box<dyn Error + Send + Sync> = Box::new(Wrapped::from(syntax()));
        assert_eq!(
            (*boxed).loggable().to_string(),
            "dyn Error: JSON syntax error at line 2 column 3"
        );
    }

    #[test]
    fn a_task_failure_is_a_fixed_phrase() {
        assert_eq!(task_failure(true), "the task panicked");
        assert_eq!(task_failure(false), "the task was cancelled");
    }

    #[test]
    fn a_redacted_value_is_a_log_safe_value() {
        fn takes(value: &dyn LogSafe) -> String {
            Safe(value).to_string()
        }
        let io = std::io::Error::other(STORED);
        assert!(takes(&io.loggable()).ends_with("I/O error (other error)"));
    }
}
