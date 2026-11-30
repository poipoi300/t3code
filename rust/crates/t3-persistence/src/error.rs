use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error(
        "The T3 Code database at {path} is damaged or is not a SQLite database, so T3 Code cannot start. To recover, quit T3 Code, then move that file and any -wal and -shm files next to it out of the folder, or replace them with a backup. T3 Code creates a new database on the next start."
    )]
    DamagedDatabase {
        path: PathBuf,
        #[source]
        cause: rusqlite::Error,
    },
    #[error(
        "Database migration head {head} is older than the minimum supported head {minimum}. Open the previous app version once to upgrade this database, then retry. The database schema was not changed."
    )]
    UnsupportedHead { head: u32, minimum: u32 },
    #[error(
        "Cannot migrate a nonempty database without a migration ledger. Open the previous app version once, then retry."
    )]
    MissingLedger,
    #[error(
        "Cannot upgrade this database's migration history: {details}. The migrator skips every id up to the highest recorded id, regardless of name. Start the build that wrote it, or report this migration history so an upgrade path can be added."
    )]
    MigrationHistory { details: String },
    #[error("Migration {id}_{name} failed: {cause}")]
    Migration {
        id: u32,
        name: &'static str,
        #[source]
        cause: Box<Error>,
    },
    #[error(
        "Another T3 Code process, usually a running server, owns {state_dir}, and this CLI would change its database schema. Use the `t3` that matches the running server, or stop that server, then retry. The database was not changed."
    )]
    ServerOwnsDatabase { state_dir: PathBuf },
    #[error(
        "Could not copy the V1 database at {source_path} to {destination_path}. The V1 database has not been migrated: {cause}"
    )]
    Import {
        source_path: PathBuf,
        destination_path: PathBuf,
        #[source]
        cause: Box<Error>,
    },
    #[error("SQLite backup did not finish copying the database; no snapshot was published")]
    IncompleteBackup,
    #[error(
        "Nested connection access to the same Database is not allowed; use the connection supplied to the closure"
    )]
    NestedAccess,
    #[error("Database synchronization lock was poisoned by a panicking caller")]
    Poisoned,
    #[error("Database blocking task failed: {0}")]
    BlockingTask(#[from] tokio::task::JoinError),
    #[error("Expected WAL mode for a reader connection, found {0}")]
    ReaderWithoutWal(String),
}

impl Error {
    pub(crate) fn with_database_path(self, path: &std::path::Path) -> Self {
        match self {
            Self::Sqlite(cause)
                if cause
                    .sqlite_error()
                    .is_some_and(|error| matches!(error.extended_code & 0xff, 11 | 26)) =>
            {
                Self::DamagedDatabase {
                    path: path.to_owned(),
                    cause,
                }
            }
            Self::Migration { id, name, cause } => Self::Migration {
                id,
                name,
                cause: Box::new(cause.with_database_path(path)),
            },
            other => other,
        }
    }
}

/// The SQLite result code of a failure, never its message: SQLite quotes the path or value it
/// was given (a failed `ATTACH` names its path).
fn sqlite_fact(error: &rusqlite::Error) -> String {
    match error {
        rusqlite::Error::SqliteFailure(failure, _) => format!("SQLite error {:?}", failure.code),
        _ => "SQLite error".to_owned(),
    }
}

impl Error {
    /// What a log line may say about this error: its kind, the SQLite result code, the I/O kind,
    /// migration ids and counts, and never a message, path or value (see `t3_contracts::log_safe`).
    /// The match is exhaustive on purpose: a new variant must be classified before it is logged.
    pub fn loggable(&self) -> t3_contracts::log_safe::LogText {
        use t3_contracts::log_safe::{LogText, io_fact, task_failure};
        LogText::new(match self {
            Self::Sqlite(error) => sqlite_fact(error),
            Self::Io(error) => format!("persistence {}", io_fact(error)),
            Self::DamagedDatabase { cause, .. } => {
                format!("database is damaged ({})", sqlite_fact(cause))
            }
            Self::UnsupportedHead { head, minimum } => {
                format!("migration head {head} is older than the minimum {minimum}")
            }
            Self::MissingLedger => "no migration ledger".to_owned(),
            Self::MigrationHistory { .. } => "inconsistent migration history".to_owned(),
            Self::Migration { id, name, cause } => {
                format!("migration {id}_{name} failed: {}", cause.loggable())
            }
            Self::ServerOwnsDatabase { .. } => "another process owns the database".to_owned(),
            Self::Import { cause, .. } => format!("V1 import failed: {}", cause.loggable()),
            Self::IncompleteBackup => "incomplete backup".to_owned(),
            Self::NestedAccess => "nested database access".to_owned(),
            Self::Poisoned => "database lock poisoned".to_owned(),
            Self::BlockingTask(error) => task_failure(error.is_panic()).to_owned(),
            Self::ReaderWithoutWal(_) => "reader connection is not in WAL mode".to_owned(),
        })
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    const SENTINEL: &str = "a harmless example sentence";

    /// SQLite's own message quotes the path or value it was given: a failed `ATTACH` names its path.
    fn quoting_failure() -> rusqlite::Error {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch(&format!(
                "ATTACH DATABASE '/nowhere/{SENTINEL}/missing.sqlite' AS other"
            ))
            .unwrap_err()
    }

    #[test]
    fn a_log_line_gets_the_code_the_kind_and_the_ids_never_a_message_or_path() {
        let failure = quoting_failure();
        assert!(failure.to_string().contains(SENTINEL), "the premise");
        let io = || std::io::Error::new(std::io::ErrorKind::NotFound, SENTINEL);
        for (error, expected) in [
            (Error::Sqlite(quoting_failure()), "SQLite error CannotOpen"),
            (Error::Io(io()), "persistence I/O error (entity not found)"),
            (
                Error::DamagedDatabase {
                    path: SENTINEL.into(),
                    cause: quoting_failure(),
                },
                "database is damaged (SQLite error CannotOpen)",
            ),
            (
                Error::UnsupportedHead {
                    head: 3,
                    minimum: 7,
                },
                "migration head 3 is older than the minimum 7",
            ),
            (
                Error::Migration {
                    id: 12,
                    name: "AddThing",
                    cause: Box::new(Error::Io(io())),
                },
                "migration 12_AddThing failed: persistence I/O error (entity not found)",
            ),
            (
                Error::MigrationHistory {
                    details: SENTINEL.into(),
                },
                "inconsistent migration history",
            ),
            (
                Error::ServerOwnsDatabase {
                    state_dir: SENTINEL.into(),
                },
                "another process owns the database",
            ),
            (
                Error::Import {
                    source_path: SENTINEL.into(),
                    destination_path: SENTINEL.into(),
                    cause: Box::new(Error::IncompleteBackup),
                },
                "V1 import failed: incomplete backup",
            ),
            (
                Error::ReaderWithoutWal(SENTINEL.into()),
                "reader connection is not in WAL mode",
            ),
        ] {
            let text = error.loggable().to_string();
            assert_eq!(text, expected);
            assert!(!text.contains(SENTINEL), "{text}");
        }
    }
}
