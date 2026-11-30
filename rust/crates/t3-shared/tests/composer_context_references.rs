#![allow(clippy::unwrap_used)]
use serde_json::{Value, json};
use t3_shared::composer_context_references::{references, sanitize_label};

fn utf16(text: &str, byte: usize) -> usize {
    text[..byte].encode_utf16().count()
}

/// The fixture is what the web's `collectComposerContextReferences` returns for each text.
#[test]
fn references_are_the_ones_the_web_finds() {
    let mut wrong = Vec::new();
    for line in include_str!("fixtures/composer_context_references.jsonl").lines() {
        let case: Value = serde_json::from_str(line).unwrap();
        let text = case["text"].as_str().unwrap();
        let found: Vec<_> = references(text)
            .map(|found| {
                json!({
                    "kind": found.kind,
                    "contextId": found.context_id,
                    "label": sanitize_label(found.label, found.kind),
                    "source": &text[found.start..found.end],
                    "start": utf16(text, found.start),
                    "end": utf16(text, found.end),
                })
            })
            .collect();
        if json!(found) != case["references"] {
            wrong.push(format!("{text:?}: {found:?}, web {}", case["references"]));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} differ, first:\n{}",
        wrong.len(),
        wrong[..wrong.len().min(5)].join("\n")
    );
}

#[test]
fn hostile_openers_are_read_once() {
    for unit in [
        "[x](t3-context://v1/",
        "](t3-context://v1/",
        "[",
        "[x](t3-context://v1/a/",
    ] {
        let text = unit.repeat(1_000_000 / unit.len());
        let start = std::time::Instant::now();
        let found = references(&text).count();
        // A rescan per opener takes minutes here; one read takes milliseconds.
        assert!(
            start.elapsed().as_secs() < 5,
            "{unit:?}: {found} in {:?}",
            start.elapsed()
        );
    }
}
