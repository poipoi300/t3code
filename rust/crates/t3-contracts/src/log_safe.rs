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
//! `t3-telemetry`'s `log_audit` test fails when a logging macro anywhere in the server's crates
//! formats anything but a literal or one of the shapes it names (this method among them), unless
//! the argument is listed there with the reason it is safe.

use std::{any::type_name, error::Error, fmt};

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

/// Text that is safe to put in a log line: it was built by a `loggable()` that names kinds, codes,
/// counts and positions, never stored, provider or user text. Only a sanctioned `loggable()` may
/// build one (`log_audit` refuses `LogText::new` anywhere else).
pub trait LogSafe: fmt::Display {}

impl LogSafe for LoggableError<'_> {}

/// The owned rendering an inherent `loggable()` returns when its facts are computed, not borrowed.
pub struct LogText(String);

impl LogText {
    pub fn new(text: String) -> Self {
        Self(text)
    }
}

impl fmt::Display for LogText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl LogSafe for LogText {}

/// What the source chain says without quoting anything: the JSON category and position, or the
/// I/O kind, of the first error in it that has one.
///
/// `Box<E>` implements `Error` by delegating `source()` to `E`'s, which skips `E` itself, so a
/// boxed leaf is matched as `Box<E>` here. A `#[error(transparent)]` variant has the same blind
/// spot (its `source()` is the payload's `source()`), and a leaf payload there cannot be matched
/// at all: give such a variant `#[error("{0}")]` with `#[from]`, which prints the same text and
/// keeps the payload in the chain. `log_audit` refuses a transparent variant over a leaf.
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
            value.to_string()
        }
        let io = std::io::Error::other(STORED);
        assert!(takes(&io.loggable()).ends_with("I/O error (other error)"));
    }
}
