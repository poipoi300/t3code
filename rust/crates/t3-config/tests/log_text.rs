//! What a log line may say about a configuration error: the variant, the JSON position or the
//! I/O kind, and never a path, a detail or a message, which can quote a setting's value.

use std::sync::{Arc, Mutex};
use t3_config::{Error, home::HomeLayout, settings::SettingsService};

const SENTINEL: &str = "SENTINEL-setting-value-4242";

/// Every event of the current thread, one line each: level, then fields.
#[derive(Clone, Default)]
struct Logged(Arc<Mutex<Vec<String>>>);
struct Fields(String);
impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write;
        let _ = write!(self.0, " {}={value:?}", field.name());
    }
}
impl tracing::Subscriber for Logged {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut fields = Fields(event.metadata().level().to_string());
        event.record(&mut fields);
        self.0.lock().unwrap().push(fields.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

fn syntax() -> serde_json::Error {
    serde_json::from_str::<serde_json::Value>("{\n  oops").unwrap_err()
}

#[tokio::test]
async fn every_variant_names_its_kind_and_none_quotes_a_value() {
    let io = || std::io::Error::new(std::io::ErrorKind::NotFound, SENTINEL);
    let panicked = tokio::spawn(async { panic!("{}", SENTINEL) })
        .await
        .unwrap_err();
    for (error, expected) in [
        (
            Error::Io {
                operation: "read settings",
                path: format!("/home/{SENTINEL}/settings.json").into(),
                source: io(),
            },
            "read settings failed: I/O error (entity not found)",
        ),
        (
            Error::Invalid {
                context: SENTINEL.into(),
                detail: SENTINEL.into(),
            },
            "invalid configuration value",
        ),
        (
            Error::ManagedPolicy {
                path: SENTINEL.into(),
                reason: SENTINEL.into(),
            },
            "managed policy refused",
        ),
        (
            Error::Json(syntax()),
            "JSON syntax error at line 2 column 3",
        ),
        (
            Error::Watch(notify::Error::generic(SENTINEL)),
            "file watch failed: generic",
        ),
        (
            Error::Watch(notify::Error::io(io())),
            "file watch failed: I/O error (entity not found)",
        ),
        (
            Error::Persistence(t3_persistence::Error::Io(io())),
            "persistence I/O error (entity not found)",
        ),
        (Error::Task(panicked), "the task panicked"),
    ] {
        let text = error.loggable().to_string();
        assert_eq!(text, expected);
        assert!(!text.contains(SENTINEL), "{text}");
    }
}

/// The review's catalogue: a `settings.json` that fails to parse resets to defaults, and the log
/// said only `t3_config::Error`. It now says what kind of failure and where.
#[tokio::test]
async fn a_settings_file_that_does_not_parse_logs_the_json_position() {
    let logged = Logged::default();
    let _guard = tracing::subscriber::set_default(logged.clone());
    let temp = tempfile::tempdir().unwrap();
    let path = HomeLayout::derive(temp.path(), false, true).settings();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, format!("{{\n  \"title\": \"{SENTINEL}\" oops")).unwrap();
    let service = SettingsService::new(&path);
    service.reload().await.unwrap();
    let lines = logged.0.lock().unwrap().clone();
    let line = lines
        .iter()
        .find(|line| line.contains("failed to parse settings.json"))
        .unwrap_or_else(|| panic!("no fallback line in {lines:?}"));
    assert!(
        line.contains("JSON syntax error at line 2 column"),
        "{line}"
    );
    assert!(!line.contains(SENTINEL), "{line}");
}
