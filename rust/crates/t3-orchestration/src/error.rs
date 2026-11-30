use t3_contracts::base_schemas::{CommandId, ThreadId};

pub type Result<T> = std::result::Result<T, Error>;

/// Forge failures whose kind drives host pauses, missing-PR backoff and watch ending.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum PullRequestHostError {
    #[error("pull request host failed: {detail}")]
    Failed { transient: bool, detail: String },
    #[error("pull request host rate limited: {detail}")]
    RateLimited {
        retry_at: Option<t3_contracts::base_schemas::IsoDateTime>,
        detail: String,
    },
    #[error("pull request not found: {detail}")]
    NotFound { detail: String },
    #[error("pull request host refused: {detail}")]
    Permanent { detail: String },
}

/// Why the runtime refused a caller's command, with TypeScript's texts.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CallerRefusal {
    /// TS `OrchestratorThreadAboveModeLimitError`: a target already runs above the caller's modes.
    #[error(
        "Thread {} now runs in {runtime_mode}/{interaction_mode} mode, above what this caller may change.",
        thread_id.0
    )]
    AboveModeLimit {
        thread_id: ThreadId,
        mode: crate::ports::decisions::dispatch_mode_limit::ModeLimit,
        runtime_mode: String,
        interaction_mode: String,
    },
    /// TS `resolveRuntimeMode` / `resolveInteractionMode`: the command would make a thread
    /// broader than the caller.
    #[error("Child {} mode {requested} is broader than parent mode {limit}.", match mode {
        crate::ports::decisions::dispatch_mode_limit::ModeLimit::Runtime => "runtime",
        crate::ports::decisions::dispatch_mode_limit::ModeLimit::Interaction => "interaction",
    })]
    Escalation {
        mode: crate::ports::decisions::dispatch_mode_limit::ModeLimit,
        requested: String,
        limit: String,
    },
    /// TS `assertSameLink`: a fenced caller may change only threads its link started.
    #[error(
        "This work was started from {label} through a linked environment, so it may change only threads that link started. A link paired with full access is not limited this way."
    )]
    OutsideLink { label: String },
}

impl CallerRefusal {
    /// TS `OrchestratorMcpFailure.code` for the refusal.
    pub fn code(&self) -> &'static str {
        use crate::ports::decisions::dispatch_mode_limit::ModeLimit;
        match self {
            Self::AboveModeLimit {
                mode: ModeLimit::Runtime,
                ..
            }
            | Self::Escalation {
                mode: ModeLimit::Runtime,
                ..
            } => "runtime_mode_escalation_denied",
            Self::AboveModeLimit {
                mode: ModeLimit::Interaction,
                ..
            }
            | Self::Escalation {
                mode: ModeLimit::Interaction,
                ..
            } => "interaction_mode_escalation_denied",
            Self::OutsideLink { .. } => "capability_denied",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Persistence(#[from] t3_persistence::Error),
    #[error(transparent)]
    Sql(#[from] t3_persistence::rusqlite::Error),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("invalid persisted {entity}: {detail}")]
    Decode {
        entity: &'static str,
        detail: String,
    },
    #[error("command {command_id:?} rejected: {reason}")]
    Rejected {
        command_id: CommandId,
        reason: String,
    },
    /// A host-side caller's command refused by its authority (`composition::CommandCaller`).
    #[error("{refusal}")]
    CallerRefused {
        command_id: CommandId,
        refusal: CallerRefusal,
    },
    #[error("thread {0:?} not found")]
    ThreadNotFound(ThreadId),
    #[error("stale commit guard")]
    Stale,
    #[error("effect {effect_id} no longer belongs to worker {worker_id}")]
    LeaseLost {
        effect_id: String,
        worker_id: String,
    },
    #[error("unsupported operation: {0}")]
    Unsupported(&'static str),
    #[error("operation cancelled")]
    Cancelled,
    #[error("event subscriber lagged; resnapshot required")]
    Lagged,
    #[error("provider: {0}")]
    Provider(#[from] crate::provider::ProviderError),
    #[error(transparent)]
    RuntimeResponse(
        #[from]
        Box<crate::ports::runs_ingestion::runtime_request_service::RuntimeRequestResponseExecutionError>,
    ),
    #[error(transparent)]
    ProviderTurnControl(
        #[from] Box<crate::ports::runs_ingestion::provider_turn_control_service::ProviderTurnControlError>,
    ),
    #[error(transparent)]
    PullRequestHost(PullRequestHostError),
    /// `orchestration.stopWorkflow`'s typed failure, as the wire carries it.
    #[error("stop workflow failed: {0:?}")]
    StopWorkflow(Box<t3_contracts::orchestration_v2::OrchestrationV2StopWorkflowError>),
    /// `orchestration.forceStopThread`'s typed failure, as the wire carries it.
    #[error("force stop failed: {0:?}")]
    ForceStopThread(Box<t3_contracts::orchestration_v2::OrchestrationV2ForceStopThreadError>),
    #[error("service {operation}: {detail}")]
    Service {
        operation: &'static str,
        detail: String,
    },
}

impl Error {
    /// What a log line may say about this error.
    ///
    /// Log lines reach stderr, files and, when configured, an OTLP exporter, and the telemetry
    /// layer only scrubs credential-shaped text. Several variants carry text that came from
    /// stored rows, a provider, a forge or the user: a Serde error quotes the value it rejected
    /// (`invalid type: string "..."`), and most `detail` and `reason` strings wrap another error's
    /// text. Those variants log their kind, and for JSON the category with its position, never
    /// the text. Persisted rows and clients still receive the full error; only logging is bounded.
    pub fn loggable(&self) -> t3_contracts::log_safe::LogText {
        t3_contracts::log_safe::LogText::new(Loggable(self).to_string())
    }
}

/// How a background task ended badly, without the panic message: a panic's text is whatever the
/// panicking code formatted, which can quote a stored value.
pub fn task_failure(error: &tokio::task::JoinError) -> &'static str {
    t3_contracts::log_safe::task_failure(error.is_panic())
}

/// The log-safe rendering of an [`Error`]; see [`Error::loggable`]. The match is exhaustive on
/// purpose: a new variant must be classified before it can be logged.
struct Loggable<'a>(&'a Error);

fn sql(
    error: &t3_persistence::rusqlite::Error,
    f: &mut std::fmt::Formatter<'_>,
) -> std::fmt::Result {
    match error {
        // SQLite's message can quote a bound value (a failed `ATTACH` names its path), so only
        // the result code is logged.
        t3_persistence::rusqlite::Error::SqliteFailure(failure, _) => {
            write!(f, "SQLite error {:?}", failure.code)
        }
        // Conversion failures wrap the decoder's error, which can quote the stored value.
        _ => f.write_str("SQLite error"),
    }
}

impl std::fmt::Display for Loggable<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Error::Persistence(t3_persistence::Error::Sqlite(error)) => sql(error, f),
            Error::Persistence(t3_persistence::Error::Io(error)) => {
                write!(f, "persistence I/O error ({})", error.kind())
            }
            Error::Persistence(_) => f.write_str("persistence error"),
            Error::Sql(error) => sql(error, f),
            Error::Json(error) => {
                use serde_json::error::Category;
                let category = match error.classify() {
                    Category::Io => "read",
                    Category::Syntax => "syntax",
                    Category::Data => "data",
                    Category::Eof => "end-of-input",
                };
                write!(f, "JSON {category} error")?;
                // `from_value` has no text to point into and reports line 0.
                if error.line() > 0 {
                    write!(f, " at line {} column {}", error.line(), error.column())?;
                }
                Ok(())
            }
            Error::Io(error) => write!(f, "I/O error ({})", error.kind()),
            Error::Decode { entity, .. } => write!(f, "invalid persisted {entity}"),
            Error::Rejected { command_id, .. } => write!(f, "command {command_id:?} rejected"),
            Error::CallerRefused { refusal, .. } => {
                write!(f, "command refused ({})", refusal.code())
            }
            Error::ThreadNotFound(thread) => write!(f, "thread {thread:?} not found"),
            Error::Stale => f.write_str("stale commit guard"),
            Error::LeaseLost {
                effect_id,
                worker_id,
            } => write!(
                f,
                "effect {effect_id} no longer belongs to worker {worker_id}"
            ),
            Error::Unsupported(operation) => write!(f, "unsupported operation: {operation}"),
            Error::Cancelled => f.write_str("operation cancelled"),
            Error::Lagged => f.write_str("event subscriber lagged; resnapshot required"),
            Error::Provider(_) => f.write_str("provider error"),
            Error::RuntimeResponse(_) => f.write_str("runtime request response failed"),
            Error::ProviderTurnControl(_) => f.write_str("provider turn control failed"),
            Error::PullRequestHost(error) => f.write_str(match error {
                PullRequestHostError::Failed {
                    transient: true, ..
                } => "pull request host failed (transient)",
                PullRequestHostError::Failed { .. } => "pull request host failed",
                PullRequestHostError::RateLimited { .. } => "pull request host rate limited",
                PullRequestHostError::NotFound { .. } => "pull request not found",
                PullRequestHostError::Permanent { .. } => "pull request host refused",
            }),
            Error::StopWorkflow(_) => f.write_str("stop workflow failed"),
            Error::ForceStopThread(_) => f.write_str("force stop failed"),
            Error::Service { operation, .. } => write!(f, "service {operation} failed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STORED: &str = "a harmless example sentence";

    fn json_data_error() -> serde_json::Error {
        serde_json::from_value::<bool>(serde_json::json!(STORED)).unwrap_err()
    }

    /// The premise of the review's R2: Serde quotes the value it rejected.
    #[test]
    fn the_serde_text_the_log_must_not_carry_quotes_the_stored_value() {
        assert!(json_data_error().to_string().contains(STORED));
    }

    #[test]
    fn variants_that_carry_text_log_their_kind_and_never_the_text() {
        let errors = [
            Error::Json(json_data_error()),
            Error::Decode {
                entity: "thing",
                detail: STORED.into(),
            },
            Error::Rejected {
                command_id: CommandId("command".into()),
                reason: STORED.into(),
            },
            Error::Service {
                operation: "operation",
                detail: STORED.into(),
            },
            Error::PullRequestHost(PullRequestHostError::Failed {
                transient: true,
                detail: STORED.into(),
            }),
            Error::PullRequestHost(PullRequestHostError::RateLimited {
                retry_at: None,
                detail: STORED.into(),
            }),
            Error::PullRequestHost(PullRequestHostError::NotFound {
                detail: STORED.into(),
            }),
            Error::PullRequestHost(PullRequestHostError::Permanent {
                detail: STORED.into(),
            }),
            Error::Provider(crate::provider::ProviderError::Operation {
                operation: crate::provider::ProviderOperation::Open,
                detail: STORED.into(),
            }),
            Error::CallerRefused {
                command_id: CommandId("command".into()),
                refusal: CallerRefusal::OutsideLink {
                    label: STORED.into(),
                },
            },
            Error::Sql(t3_persistence::rusqlite::Error::FromSqlConversionFailure(
                0,
                t3_persistence::rusqlite::types::Type::Text,
                Box::new(json_data_error()),
            )),
        ];
        for error in errors {
            let text = error.loggable().to_string();
            assert!(!text.contains(STORED), "{error:?} logs {text:?}");
            assert!(!text.is_empty());
        }
    }

    /// SQLite's own message can quote a bound value: a failed `ATTACH` names the path it was given.
    #[test]
    fn a_sqlite_failure_logs_its_code_and_never_its_message() {
        let connection = t3_persistence::rusqlite::Connection::open_in_memory().unwrap();
        let failure = connection
            .execute(
                "ATTACH DATABASE ?1 AS other",
                [format!("/nowhere/{STORED}/missing.sqlite")],
            )
            .unwrap_err();
        assert!(failure.to_string().contains(STORED), "{failure}");
        for error in [
            Error::Sql(failure),
            Error::Persistence(t3_persistence::Error::Sqlite(
                connection
                    .execute(
                        "ATTACH DATABASE ?1 AS other",
                        [format!("/nowhere/{STORED}/missing.sqlite")],
                    )
                    .unwrap_err(),
            )),
            Error::Persistence(t3_persistence::Error::Io(std::io::Error::other(STORED))),
            Error::Io(std::io::Error::other(STORED)),
        ] {
            let text = error.loggable().to_string();
            assert!(!text.contains(STORED), "{error:?} logs {text:?}");
        }
    }

    #[test]
    fn a_json_error_logs_its_category_and_position() {
        assert_eq!(
            Error::Json(json_data_error()).loggable().to_string(),
            "JSON data error"
        );
        let syntax = serde_json::from_str::<serde_json::Value>("{\n  oops").unwrap_err();
        assert_eq!(
            Error::Json(syntax).loggable().to_string(),
            "JSON syntax error at line 2 column 3"
        );
    }

    #[test]
    fn errors_without_stored_text_keep_their_wording() {
        assert_eq!(
            Error::Cancelled.loggable().to_string(),
            "operation cancelled"
        );
        assert_eq!(
            Error::Service {
                operation: "checkpoint",
                detail: STORED.into()
            }
            .loggable()
            .to_string(),
            "service checkpoint failed"
        );
    }
}
