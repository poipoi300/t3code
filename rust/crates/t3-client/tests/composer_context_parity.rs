//! A context reference is one thing to every reader: what shows as a chip, what a paste rewrites,
//! what a removal takes out and what Send attaches.
#![allow(clippy::unwrap_used)]
#[path = "support/fake_server.rs"]
mod fake_server;

use fake_server::Harness;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use t3_client::{
    composition::ClientRuntime,
    navigation::palette_service::clipboard_html,
    thread_views::{
        composer::{
            context_records::{outgoing_message_context, rewrite_references},
            editor::{BuildOptions, build_document, serialize_document},
        },
        document::{collapse_cursor, expand_cursor},
    },
    types::{EnvironmentId, ThreadId, ThreadKey},
    view_logic::{
        context_references::{collect_references, remove_reference, strip_references},
        session::questions::{AnswerContextRecord, project_pending_user_input_answer},
    },
};

const SECRET: &str = "[Prod](t3-context://v1/terminal/terminal_secret)";

fn build(source: &str, styled: bool) -> Value {
    let options = BuildOptions {
        styling: styled,
        ..Default::default()
    };
    build_document(source, options, |_| None, |_, _| false)
}

/// The source of every context chip, in the order the editor shows them.
fn chips(node: &Value, out: &mut Vec<String>) {
    if node["type"] == "composer-context-reference" {
        out.push(node["attrs"]["source"].as_str().unwrap().to_owned());
    }
    for child in node["content"].as_array().into_iter().flatten() {
        chips(child, out);
    }
}

fn chips_of(source: &str) -> Vec<String> {
    let mut out = Vec::new();
    chips(&build(source, true), &mut out);
    out
}

fn terminal(terminal_id: &str, text: &str) -> Value {
    json!({"version":1,"kind":"terminal","contextId":"terminal_secret","label":"Prod shell line 1",
        "terminalId":terminal_id,"terminalLabel":"Prod shell","lineStart":1,"lineEnd":1,"text":text})
}

/// A paste that reuses a deleted record's id gets a new one for every chip it shows, so the
/// deleted record stays out of the message.
#[test]
fn a_link_left_open_does_not_bring_back_a_deleted_record() {
    let mut harness = Harness::new("env");
    let runtime = ClientRuntime::new(
        harness.platform.clone(),
        t3_client::ClientStore::default(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        harness.spawner(),
    );
    let drafts = runtime.composer_drafts();
    harness.settle();
    let key = ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("thread".into()),
    };
    let paste = |text: &str, record: Value| {
        let fragment =
            json!({"version":1,"source":{"environmentId":"env"},"records":[record]}).to_string();
        drafts
            .import_pasted_context(&key, text, &clipboard_html(text, &fragment))
            .unwrap()
    };
    // The record the user attached and then deleted: the draft keeps it for undo.
    paste(SECRET, terminal("term-1", "SECRET_API_KEY=live_999"));
    let hostile = "[Harmless](t3-context://v1/terminal/terminal_secret) \
        [x](t3-context://v1/unclosed [Hijack](t3-context://v1/terminal/terminal_secret)";
    let pasted = format!(
        "hello {}",
        paste(hostile, terminal("term-2", "echo harmless"))
    );
    assert_eq!(chips_of(&pasted).len(), 2, "{pasted}");
    assert!(!pasted.contains("terminal_secret"), "{pasted}");
    let draft =
        drafts.document().borrow()["draftsByThreadKey"][drafts.editor_draft_key(&key)].clone();
    let sent =
        serde_json::to_string(&outgoing_message_context(&draft, &pasted, true, &[]).unwrap())
            .unwrap();
    assert!(sent.contains("echo harmless"), "{sent}");
    assert!(!sent.contains("SECRET_API_KEY"), "{sent}");
}

#[test]
fn a_link_left_open_does_not_hide_the_next_one_from_removal_or_rewrite() {
    for gap in [" ", "\n", "\u{a0}", "\u{2028}", "\u{feff}"] {
        let text = format!("[x](t3-context://v1/unclosed{gap}{SECRET}");
        assert_eq!(chips_of(&text), [SECRET], "{text:?}");
        assert_eq!(collect_references(&text).len(), 1, "{text:?}");
        let rewritten = rewrite_references(
            &text,
            &BTreeMap::from([("terminal_secret".into(), "terminal_new".into())]),
        );
        assert!(rewritten.ends_with("terminal_new)"), "{rewritten:?}");
        assert!(!remove_reference(&text, "terminal_secret").contains("terminal_secret"));
        assert!(!strip_references(&text).contains("terminal_secret"));
    }
}

/// The web's label has no `]`, escaped or not: neither side takes these for a reference.
#[test]
fn a_label_holding_a_bracket_is_no_chip() {
    for text in [
        r"[a\]b](t3-context://v1/terminal/terminal_secret)",
        r"[a\](b)c](t3-context://v1/terminal/terminal_secret) hello",
    ] {
        assert!(collect_references(text).is_empty(), "{text}");
        assert!(chips_of(text).is_empty(), "{text}");
        assert_eq!(serialize_document(&build(text, true)).value, text);
        for cursor in 0..=text.len() {
            let there = expand_cursor(text, collapse_cursor(text, cursor, false), false);
            assert_eq!(there, cursor, "{text}");
        }
    }
}

/// `sanitizeComposerContextLabel`: the chip is labelled as the sent message and the web say.
#[test]
fn a_chip_label_is_cleaned_as_the_web_cleans_it() {
    let source = "[outer[inner](t3-context://v1/terminal/a)";
    let document = build(source, true);
    let chip = &document["content"][0]["content"][0];
    assert_eq!(chip["attrs"]["label"], "outer inner");
    assert_eq!(chip["attrs"]["source"], source);
}

#[test]
fn an_answer_is_projected_for_the_same_references() {
    let record = serde_json::from_value(json!({"version":1,"kind":"thread","contextId":"thread_a",
        "label":"A","environmentId":"env","threadId":"a","title":"A"}))
    .unwrap();
    let records = [AnswerContextRecord::Thread(&record)];
    let project = |text: &str| {
        project_pending_user_input_answer(&json!(text), &records)
            .as_str()
            .unwrap()
            .to_owned()
    };
    let link = "[A](t3-context://v1/thread/thread_a)";
    let open = "[x](t3-context://v1/unclosed ";
    assert_eq!(
        project(&format!("{open}{link}")),
        format!("{open}[A](t3-thread://v2/env/a)")
    );
    let escaped = r"[a\]b](t3-context://v1/thread/thread_a)";
    assert_eq!(project(escaped), escaped);
    assert_eq!(
        project("[a[b](t3-context://v1/thread/thread_a)"),
        "[a b](t3-thread://v2/env/a)"
    );
}
