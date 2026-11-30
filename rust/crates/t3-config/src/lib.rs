//! Native server configuration and compatible T3 home files. Not a wasm crate.

pub mod config;
mod defaults;
pub mod environment;
mod events;
mod files;
pub mod home;
pub mod keybindings;
pub mod policy;
pub mod policy_sources;
pub mod runtime;
pub mod secrets;
pub mod settings;
mod settings_migrations;
mod watch;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{operation} failed at {path}: {source}")]
    Io {
        operation: &'static str,
        path: std::path::PathBuf,
        source: std::io::Error,
    },
    #[error("invalid {context}: {detail}")]
    Invalid { context: String, detail: String },
    /// `ManagedPolicyFileError` for a platform source: the server will not start.
    #[error(
        "T3 Code cannot use the managed policy at {path}: {reason}. It will not start until an administrator fixes this."
    )]
    ManagedPolicy { path: String, reason: String },
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Watch(#[from] notify::Error),
    #[error(transparent)]
    Persistence(#[from] t3_persistence::Error),
    #[error("blocking configuration task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
}
impl Error {
    /// What a log line may say about this error: the variant, the operation T3 named, the JSON
    /// category and position, the I/O kind, the watcher's closed error kind and the persistence
    /// code; never a path, a detail or a message, which can quote a setting's value. The match is
    /// exhaustive on purpose: a new variant must be classified before it is logged.
    pub fn loggable(&self) -> t3_contracts::log_safe::LogText {
        use t3_contracts::log_safe::{LogText, io_fact, json_fact, task_failure};
        LogText::new(match self {
            Self::Io {
                operation, source, ..
            } => format!("{operation} failed: {}", io_fact(source)),
            Self::Invalid { .. } => "invalid configuration value".to_owned(),
            Self::ManagedPolicy { .. } => "managed policy refused".to_owned(),
            Self::Json(error) => json_fact(error),
            Self::Watch(error) => format!(
                "file watch failed: {}",
                match &error.kind {
                    notify::ErrorKind::Generic(_) => "generic".to_owned(),
                    notify::ErrorKind::Io(io) => io_fact(io),
                    notify::ErrorKind::PathNotFound => "path not found".to_owned(),
                    notify::ErrorKind::WatchNotFound => "watch not found".to_owned(),
                    notify::ErrorKind::InvalidConfig(_) =>
                        "invalid watcher configuration".to_owned(),
                    notify::ErrorKind::MaxFilesWatch => "watch limit reached".to_owned(),
                }
            ),
            Self::Persistence(error) => error.loggable().to_string(),
            Self::Task(error) => task_failure(error.is_panic()).to_owned(),
        })
    }
}

pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn invalid(context: impl Into<String>, detail: impl Into<String>) -> Error {
    Error::Invalid {
        context: context.into(),
        detail: detail.into(),
    }
}
