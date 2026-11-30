//! What a line written through `t3_contracts::log` carries.

use std::sync::{Arc, Mutex};
use t3_contracts::{
    log,
    log_safe::{LogError as _, LogTag},
};
use tracing::field::{Field, Visit};

/// Records each event and new span as `target: name=value;...`.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<String>>>);
struct Line(String);
impl Visit for Line {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0.push_str(&format!("{}={value:?};", field.name()));
    }
}
impl Captured {
    fn push(&self, line: String) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).push(line);
    }
}
impl tracing::Subscriber for Captured {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        let mut line = Line(format!("span {}: ", span.metadata().name()));
        span.record(&mut line);
        self.push(line.0);
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let meta = event.metadata();
        let mut line = Line(format!("{} {}: ", meta.level(), meta.target()));
        event.record(&mut line);
        self.push(line.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

struct Phase;
impl LogTag for Phase {
    fn log_tag(&self) -> &'static str {
        "Boot"
    }
}

#[test]
fn a_line_carries_the_callers_target_its_fields_and_the_message_verbatim() {
    let captured = Captured::default();
    let _guard = tracing::subscriber::set_default(captured.clone());
    let thread = t3_contracts::ThreadId::from("thread-1");
    let io = std::io::Error::other("a harmless example sentence");
    let missing: Option<u8> = None;
    #[allow(unused_variables)]
    let secret = "never captured";
    log::warn!(
        thread = &thread,
        count = 3_usize,
        phase = Phase.log_tag(),
        missing = missing,
        error = io.loggable(),
        "kept {secret} as written"
    );
    let _span = log::info_span!("example.work", thread = &thread);
    log::info!("done");
    let lines = captured.0.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let target = module_path!();
    assert_eq!(
        lines,
        vec![
            format!(
                "WARN {target}: message=kept {{secret}} as written;thread=thread-1;count=3;phase=Boot;missing=-;error={};",
                io.loggable()
            ),
            "span example.work: thread=thread-1;".to_owned(),
            format!("INFO {target}: message=done;"),
        ]
    );
}

/// A number or a flag reaches the layers with its type, so the log file and an OTLP exporter keep
/// numeric and boolean attributes; everything else is its text.
#[test]
fn numbers_and_flags_keep_their_type() {
    #[derive(Clone, Default)]
    struct Types(Arc<Mutex<Vec<String>>>);
    struct Kinds(Vec<String>);
    impl Visit for Kinds {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0.push(format!("{}:text={value:?}", field.name()));
        }
        fn record_u64(&mut self, field: &Field, value: u64) {
            self.0.push(format!("{}:u64={value}", field.name()));
        }
        fn record_i64(&mut self, field: &Field, value: i64) {
            self.0.push(format!("{}:i64={value}", field.name()));
        }
        fn record_f64(&mut self, field: &Field, value: f64) {
            self.0.push(format!("{}:f64={value}", field.name()));
        }
        fn record_bool(&mut self, field: &Field, value: bool) {
            self.0.push(format!("{}:bool={value}", field.name()));
        }
    }
    impl tracing::Subscriber for Types {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            let mut kinds = Kinds(Vec::new());
            span.record(&mut kinds);
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(kinds.0);
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let mut kinds = Kinds(Vec::new());
            event.record(&mut kinds);
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(kinds.0);
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    let types = Types::default();
    let _guard = tracing::subscriber::set_default(types.clone());
    let count = 7_usize;
    let present = Some(2_u32);
    let absent: Option<u32> = None;
    log::warn!(
        count = count,
        borrowed = &count,
        small = 3_u8,
        signed = -4_i32,
        ratio = 1.5_f64,
        flag = true,
        present = present,
        absent = absent,
        name = "fixed",
        "x"
    );
    let _span = log::info_span!("example.typed", count = count);
    let seen = types.0.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(
        seen,
        [
            "message:text=x",
            "count:u64=7",
            "borrowed:u64=7",
            "small:u64=3",
            "signed:i64=-4",
            "ratio:f64=1.5",
            "flag:bool=true",
            "present:u64=2",
            "absent:text=-",
            "name:text=fixed",
            "count:u64=7",
        ]
    );
}
