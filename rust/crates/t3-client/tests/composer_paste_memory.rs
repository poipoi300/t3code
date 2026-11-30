//! What parsing a hostile fragment may allocate. One test, so the process's peak is its own.
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used)]

use std::time::{Duration, Instant};

use t3_client::{
    navigation::palette_service::clipboard_html, thread_views::composer::paste_context,
};

/// `VmRSS` or `VmHWM` of this process, in bytes.
fn status(field: &str) -> usize {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|line| line.starts_with(field)).unwrap();
    let kib: usize = line.split_whitespace().nth(1).unwrap().parse().unwrap();
    kib * 1024
}

fn thread_with(junk: &str) -> String {
    format!(
        r#"{{"version":1,"kind":"thread","contextId":"thread_b","label":"B","environmentId":"env","threadId":"b","title":"B","junk":{junk}}}"#
    )
}

fn unknown_with(payload: &str) -> String {
    format!(
        r#"{{"version":1,"kind":"future-kind","contextId":"future_1","label":"F","payload":{payload}}}"#
    )
}

/// `count` chains of `depth` nested single-key objects.
fn chains(count: usize, depth: usize) -> String {
    let chain = format!("{}0{}", r#"{"a":"#.repeat(depth), "}".repeat(depth));
    format!("[{}]", vec![chain; count].join(","))
}

/// Parses a fragment of one record and returns whether it was usable, failing past a budget of
/// time, or of memory in proportion to the JSON.
fn measure(label: &str, record: String) -> bool {
    let json =
        format!(r#"{{"version":1,"source":{{"environmentId":"env"}},"records":[{record}]}}"#);
    drop(record);
    let html = clipboard_html("x", &json);
    let size = json.len();
    drop(json);
    // Resets the peak to what is resident now.
    std::fs::write("/proc/self/clear_refs", "5").unwrap();
    let before = status("VmRSS");
    let started = Instant::now();
    let parsed = paste_context::fragment_from_html(&html);
    let took = started.elapsed();
    let added = status("VmHWM").saturating_sub(before);
    let usable = matches!(parsed, Ok(Some(_)));
    eprintln!("{label}: json {size} bytes, added peak {added} bytes, {took:?}, usable {usable}");
    // The decoded JSON and one record's copy of it, with room for the allocator.
    assert!(added < 3 * size + (24 << 20), "{label}: {added} bytes");
    let budget = Duration::from_secs(if cfg!(debug_assertions) { 20 } else { 1 });
    assert!(took < budget, "{label}: {took:?}");
    usable
}

#[test]
fn hostile_nesting_and_unknown_fields_cost_no_more_than_their_text() {
    // The review's three payloads: depth-120 chains in a field no record has, in an unknown
    // record's payload, and that again beside a 38 MB string.
    assert!(!measure("A1", thread_with(&chains(4_130, 120))));
    assert!(!measure("A2", unknown_with(&chains(4_130, 120))));
    let long = "€".repeat(12_900_000);
    let both = format!(r#"[{},"{long}"]"#, chains(4_130, 120));
    assert!(!measure("A3", unknown_with(&both)));
    drop(long);
    // Within the depth limit: unknown fields are skipped, and an oversized payload is dropped
    // before it is built.
    assert!(measure("shallow junk", thread_with(&chains(15_000, 10))));
    assert!(measure(
        "shallow payload",
        unknown_with(&chains(15_000, 10))
    ));
    let flat = format!("[{}]", vec![r#"{"a":0}"#; 190_000].join(","));
    assert!(measure("flat junk", thread_with(&flat)));
    assert!(measure("flat payload", unknown_with(&flat)));
}
