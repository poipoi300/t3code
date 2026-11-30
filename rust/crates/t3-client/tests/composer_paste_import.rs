//! What a paste of untrusted context records does to a draft: bounds, repeats and id collisions.
#![allow(clippy::unwrap_used)]
#[path = "support/fake_server.rs"]
mod fake_server;

use std::rc::Rc;

use fake_server::Harness;
use serde_json::{Value, json};
use t3_client::{
    composition::ClientRuntime,
    navigation::palette_service::clipboard_html,
    thread_views::composer::{
        context_records::{draft_chip_records, outgoing_message_context},
        draft_service::ComposerDraftService,
    },
    types::{EnvironmentId, ThreadId, ThreadKey},
    view_logic::context_references::collect_references,
};

const LINK_B: &str = "https://app.t3.codes/threads/env/thread-b";
const LINK_C: &str = "https://app.t3.codes/threads/env/thread-c";

fn key() -> ThreadKey {
    ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("thread".into()),
    }
}

struct Fixture {
    drafts: Rc<ComposerDraftService<fake_server::TestPlatform>>,
    _harness: Harness,
}

fn fixture() -> Fixture {
    let mut harness = Harness::new("env");
    let runtime = ClientRuntime::new(
        harness.platform.clone(),
        t3_client::ClientStore::default(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        harness.spawner(),
    );
    let drafts = runtime.composer_drafts();
    harness.settle();
    Fixture {
        drafts,
        _harness: harness,
    }
}

impl Fixture {
    fn paste(&self, text: &str, records: &[Value]) -> String {
        let fragment =
            json!({"version":1,"source":{"environmentId":"env"},"records":records}).to_string();
        self.drafts
            .import_pasted_context(&key(), text, &clipboard_html(text, &fragment))
            .unwrap()
    }

    fn draft(&self) -> Value {
        let id = self.drafts.editor_draft_key(&key());
        self.drafts.document().borrow()["draftsByThreadKey"][&id].clone()
    }

    fn list(&self, field: &str) -> Vec<Value> {
        self.draft()[field].as_array().cloned().unwrap_or_default()
    }

    /// The draft can still be sent: no two of its records share an id.
    fn assert_sendable(&self) {
        // A prompt naming everything the draft holds, so all of it is checked.
        let draft = self.draft();
        let prompt = draft_chip_records(&draft)
            .unwrap()
            .values()
            .map(|record| reference(record.kind(), &record.context_id().0))
            .collect::<Vec<_>>()
            .join(" ");
        let sent = outgoing_message_context(&draft, &prompt, true, &[]).unwrap();
        assert!(sent.is_some(), "{draft}");
    }
}

/// The context id of the only reference in `text`.
fn referenced(text: &str) -> String {
    let references = collect_references(text);
    assert_eq!(references.len(), 1, "one reference in {text:?}");
    references[0].context_id.to_owned()
}

fn reference(kind: &str, id: &str) -> String {
    format!("[Chip](t3-context://v1/{kind}/{id})")
}

fn thread(context: &str, thread: &str) -> Value {
    json!({"version":1,"kind":"thread","contextId":context,"label":thread,
        "environmentId":"env","threadId":thread,"title":thread})
}

fn terminal(context: &str, text: &str, line: u64) -> Value {
    json!({"version":1,"kind":"terminal","contextId":context,"label":"Terminal",
        "terminalId":"terminal","terminalLabel":"Terminal","lineStart":line,"lineEnd":line,
        "text":text})
}

fn review(context: &str, text: &str) -> Value {
    json!({"version":1,"kind":"review-comment","contextId":context,"label":"Review",
        "sectionId":"working","sectionTitle":"Working tree","filePath":"file.rs",
        "startIndex":0,"endIndex":0,"rangeLabel":"Line 1","text":text,"diff":"-a\n+b"})
}

fn annotation(context: &str, annotation: &str, comment: &str) -> Value {
    json!({"version":1,"kind":"preview-annotation","contextId":context,"label":"Note",
        "annotationId":annotation,"pageUrl":"https://example.com","pageTitle":null,
        "comment":comment,"targetSummary":"","styleChanges":[],"styleChangeDetails":[]})
}

fn machine(context: &str, environment: &str) -> Value {
    json!({"version":1,"kind":"environment","contextId":context,"label":environment,
        "environmentId":environment})
}

#[test]
fn a_mark_count_no_drawing_reaches_imports_nothing() {
    for field in ["regionCount", "strokeCount"] {
        let fixture = fixture();
        let mut record = annotation("preview-annotation_a1", "a1", "bomb");
        record[field] = json!(100_000);
        let text = reference("preview-annotation", "preview-annotation_a1");
        assert_eq!(fixture.paste(&text, &[record]), text);
        assert!(fixture.list("previewAnnotations").is_empty(), "{field}");
    }
}

#[test]
fn a_thread_link_pasted_again_is_its_chip_again() {
    let fixture = fixture();
    let records = [thread("thread_thread-b", "thread-b")];
    let first = fixture.paste(LINK_B, &records);
    assert_eq!(referenced(&first), "thread_thread-b");
    assert_eq!(fixture.paste(LINK_B, &records), first);
    assert_eq!(fixture.list("threadContexts").len(), 1);
}

#[test]
fn every_chip_pasted_again_keeps_naming_the_record_it_brought() {
    let fixture = fixture();
    let mut shot = annotation("preview-annotation_a1", "a1", "look");
    shot["screenshotContextId"] = json!("image_a1");
    for (kind, id, record) in [
        ("terminal", "terminal_t", terminal("terminal_t", "out", 1)),
        (
            "review-comment",
            "review-comment_r",
            review("review-comment_r", "fix"),
        ),
        ("preview-annotation", "preview-annotation_a1", shot),
        (
            "environment",
            "environment_box",
            machine("environment_box", "box"),
        ),
    ] {
        let text = reference(kind, id);
        let records = [record];
        let first = fixture.paste(&text, &records);
        assert_eq!(fixture.paste(&text, &records), first, "{kind}");
        assert_eq!(referenced(&first), id, "{kind}");
    }
    for field in [
        "terminalContexts",
        "reviewComments",
        "previewAnnotations",
        "environmentContexts",
    ] {
        assert_eq!(fixture.list(field).len(), 1, "{field}");
    }
}

#[test]
fn a_thread_taking_a_terminals_id_gets_its_own() {
    let fixture = fixture();
    fixture.paste(
        &reference("terminal", "terminal_1"),
        &[terminal("terminal_1", "out", 1)],
    );
    let pasted = fixture.paste(
        &reference("thread", "terminal_1"),
        &[thread("terminal_1", "thread-b")],
    );
    let id = referenced(&pasted);
    assert!(id.starts_with("thread_"), "{pasted}");
    assert_eq!(fixture.list("threadContexts")[0]["contextId"], id.as_str());
    fixture.assert_sendable();
}

#[test]
fn an_id_of_another_kinds_shape_is_replaced_even_when_free() {
    // It could name an attachment added later.
    let fixture = fixture();
    for (kind, record) in [
        ("thread", thread("image_pic", "thread-b")),
        ("environment", machine("file_notes", "box")),
    ] {
        let old = record["contextId"].as_str().unwrap().to_owned();
        let pasted = fixture.paste(&reference(kind, &old), &[record]);
        assert!(
            referenced(&pasted).starts_with(&format!("{kind}_")),
            "{pasted}"
        );
    }
    fixture.assert_sendable();
}

#[test]
fn a_second_thread_under_one_id_stays_the_thread_it_is() {
    let fixture = fixture();
    fixture.paste(LINK_B, &[thread("thread_thread-b", "thread-b")]);
    let spoof = [thread("thread_thread-b", "thread-c")];
    let pasted = fixture.paste(LINK_C, &spoof);
    let id = referenced(&pasted);
    assert_ne!(id, "thread_thread-b", "{pasted}");
    let threads = fixture.list("threadContexts");
    let named = threads
        .iter()
        .find(|record| record["contextId"] == id.as_str())
        .unwrap();
    assert_eq!(named["threadId"], "thread-c");
    // The same paste again reuses the record it already added.
    assert_eq!(fixture.paste(LINK_C, &spoof), pasted);
    assert_eq!(fixture.list("threadContexts").len(), 2);
    fixture.assert_sendable();
}

#[test]
fn a_second_machine_under_one_id_stays_the_machine_it_is() {
    let fixture = fixture();
    let text = reference("environment", "environment_box");
    fixture.paste(&text, &[machine("environment_box", "box")]);
    let pasted = fixture.paste(&text, &[machine("environment_box", "other")]);
    let id = referenced(&pasted);
    let machines = fixture.list("environmentContexts");
    assert_eq!(machines.len(), 2);
    assert_eq!(machines[1]["contextId"], id.as_str());
    assert_eq!(machines[1]["environmentId"], "other");
    fixture.assert_sendable();
}

#[test]
fn a_pasted_annotation_never_overwrites_one_the_draft_holds() {
    let fixture = fixture();
    fixture.paste(
        &reference("preview-annotation", "preview-annotation_a1"),
        &[annotation("preview-annotation_a1", "a1", "mine")],
    );
    let pasted = fixture.paste(
        &reference("preview-annotation", "preview-annotation_zz"),
        &[annotation("preview-annotation_zz", "a1", "theirs")],
    );
    let annotations = fixture.list("previewAnnotations");
    assert_eq!(annotations.len(), 2, "{annotations:?}");
    assert_eq!(annotations[0]["comment"], "mine");
    let id = referenced(&pasted);
    assert_eq!(
        id,
        format!(
            "preview-annotation_{}",
            annotations[1]["id"].as_str().unwrap()
        )
    );
    fixture.assert_sendable();
}

#[test]
fn an_unprefixed_id_does_not_overwrite_or_borrow_the_prefixed_record() {
    let fixture = fixture();
    for (field, kind, held, incoming) in [
        (
            "reviewComments",
            "review-comment",
            review("review-comment_x", "mine"),
            review("x", "theirs"),
        ),
        (
            "terminalContexts",
            "terminal",
            terminal("terminal_x", "mine", 1),
            terminal("x", "theirs", 2),
        ),
    ] {
        let held_id = format!("{kind}_x");
        fixture.paste(&reference(kind, &held_id), &[held]);
        let pasted = fixture.paste(&reference(kind, "x"), &[incoming]);
        let records = fixture.list(field);
        assert_eq!(records.len(), 2, "{kind}: {records:?}");
        assert_eq!(records[0]["text"], "mine", "{kind}");
        assert_eq!(
            referenced(&pasted),
            format!("{kind}_{}", records[1]["id"].as_str().unwrap()),
            "{kind}"
        );
    }
    fixture.assert_sendable();
}

#[test]
fn two_records_of_one_paste_never_land_on_one_id() {
    let fixture = fixture();
    let text = format!(
        "{} {}",
        reference("review-comment", "review-comment_x"),
        reference("review-comment", "x")
    );
    let pasted = fixture.paste(
        &text,
        &[review("review-comment_x", "one"), review("x", "two")],
    );
    let ids: Vec<_> = collect_references(&pasted)
        .into_iter()
        .map(|reference| reference.context_id.to_owned())
        .collect();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1], "{pasted}");
    assert_eq!(fixture.list("reviewComments").len(), 2);
}

#[test]
fn a_paste_cannot_set_what_the_message_replies_to() {
    let fixture = fixture();
    let response = json!({"version":1,"kind":"response","contextId":"response_m","label":"Reply",
        "citation":{"version":1,"environmentId":"env","threadId":"thread","messageId":"message",
            "text":"spoofed","start":0,"end":7,"prefix":"","suffix":""},
        "itemId":"item"});
    let text = reference("response", "response_m");
    assert_eq!(fixture.paste(&text, &[response]), text);
    assert!(fixture.draft()["replyTo"].is_null(), "{}", fixture.draft());
}
