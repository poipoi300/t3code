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

/// What the source chain says without quoting anything: the JSON category and position, or the
/// I/O kind, of the first error in it that has one.
pub fn chain_fact(error: &(dyn Error + 'static)) -> Option<String> {
    let mut current = Some(error);
    while let Some(error) = current {
        if let Some(json) = error.downcast_ref::<serde_json::Error>() {
            return Some(json_fact(json));
        }
        if let Some(io) = error.downcast_ref::<std::io::Error>() {
            return Some(format!("I/O error ({})", io.kind()));
        }
        current = error.source();
    }
    None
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
        f.write_str(self.type_name)?;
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
}
