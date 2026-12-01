//! A record whose chip was deleted stays in memory for undo and out of storage, so reloading the
//! drafts cannot put the chip back.
#![allow(clippy::unwrap_used)]
#[path = "support/fake_server.rs"]
mod fake_server;

use fake_server::{Harness, TestPlatform};
use serde_json::{Value, json};
use std::rc::Rc;
use t3_client::{
    composition::ClientRuntime,
    navigation::palette_service::clipboard_html,
    thread_views::composer::draft_service::ComposerDraftService,
    types::{EnvironmentId, ThreadId, ThreadKey},
    view_logic::context_references::collect_references,
    view_logic::session::questions::question_attachment_draft_id,
};

fn key() -> ThreadKey {
    ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("thread".into()),
    }
}

fn flush(harness: &mut Harness, drafts: &Rc<ComposerDraftService<TestPlatform>>) {
    let drafts = drafts.clone();
    harness.run(async move { drafts.flush().await.unwrap() });
}

fn load(harness: &mut Harness, drafts: &Rc<ComposerDraftService<TestPlatform>>) {
    let drafts = drafts.clone();
    harness.run(async move { drafts.load().await.unwrap() });
}

fn count(drafts: &ComposerDraftService<TestPlatform>, draft: &str, field: &str) -> usize {
    drafts.document().borrow()["draftsByThreadKey"][draft][field]
        .as_array()
        .map_or(0, Vec::len)
}

fn records() -> [(&'static str, &'static str, Value); 3] {
    [
        (
            "terminalContexts",
            "[T](t3-context://v1/terminal/terminal_t)",
            json!({"version":1,"kind":"terminal","contextId":"terminal_t","label":"T",
                "terminalId":"term-1","terminalLabel":"Shell","lineStart":1,"lineEnd":1,"text":"ls"}),
        ),
        (
            "reviewComments",
            "[R](t3-context://v1/review-comment/review-comment_r)",
            json!({"version":1,"kind":"review-comment","contextId":"review-comment_r","label":"R",
                "sectionId":"s","sectionTitle":"S","filePath":"a.rs","startIndex":0,"endIndex":0,
                "rangeLabel":"+1","text":"why","diff":"+a"}),
        ),
        (
            "threadContexts",
            "[Th](t3-context://v1/thread/thread_a)",
            json!({"version":1,"kind":"thread","contextId":"thread_a","label":"Th",
                "environmentId":"env","threadId":"a","title":"Th"}),
        ),
    ]
}

#[test]
fn a_deleted_chip_does_not_come_back_after_a_reload() {
    let mut harness = Harness::new("env");
    let runtime = ClientRuntime::new(
        harness.platform.clone(),
        t3_client::ClientStore::default(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        harness.spawner(),
    );
    let drafts = runtime.composer_drafts();
    harness.settle();
    let mut links = Vec::new();
    for (_, link, record) in records() {
        let fragment =
            json!({"version":1,"source":{"environmentId":"env"},"records":[record]}).to_string();
        links.push(
            drafts
                .import_pasted_context(&key(), link, &clipboard_html(link, &fragment))
                .unwrap(),
        );
    }
    let draft = drafts.editor_draft_key(&key());
    let all = links.join(" ");
    assert_eq!(collect_references(&all).len(), 3);
    // Every chip deleted but the last.
    let kept = format!("hello {}", links[2]);
    drafts.set_prompt(&key(), all, 0).unwrap();
    flush(&mut harness, &drafts);
    drafts.set_prompt(&key(), kept.clone(), 0).unwrap();
    flush(&mut harness, &drafts);
    // Undo still has the records, and a reload of unchanged storage keeps them.
    for _ in 0..2 {
        for (field, _, _) in records() {
            assert_eq!(count(&drafts, &draft, field), 1, "{field}");
        }
        assert_eq!(&*drafts.view(&key()).prompt, &*kept);
        load(&mut harness, &drafts);
    }

    let fresh = Rc::new(ComposerDraftService::new(Rc::new(harness.platform.clone())));
    load(&mut harness, &fresh);
    assert_eq!(&*fresh.view(&key()).prompt, &*kept);
    assert_eq!(count(&fresh, &draft, "terminalContexts"), 0);
    assert_eq!(count(&fresh, &draft, "reviewComments"), 0);
    assert_eq!(count(&fresh, &draft, "threadContexts"), 1);
}

/// A question's answer may name a review comment the thread's draft holds.
#[test]
fn a_record_a_question_answer_refers_to_is_kept() {
    let mut harness = Harness::new("env");
    let drafts = Rc::new(ComposerDraftService::new(Rc::new(harness.platform.clone())));
    load(&mut harness, &drafts);
    let comment = json!({"id":"r","sectionId":"s","sectionTitle":"S","filePath":"a.rs",
        "startIndex":0,"endIndex":0,"rangeLabel":"+1","text":"why","diff":"+a"});
    let answer = "see [R](t3-context://v1/review-comment/review-comment_r)";
    drafts
        .set_prompt_key("env:thread", "plain".into(), 5)
        .unwrap();
    let question = question_attachment_draft_id(&key(), "request", "scope");
    drafts.set_prompt_key(&question, answer.into(), 0).unwrap();
    drafts.document().borrow_mut()["draftsByThreadKey"]["env:thread"]["reviewComments"] =
        json!([comment]);
    flush(&mut harness, &drafts);
    let fresh = Rc::new(ComposerDraftService::new(Rc::new(harness.platform.clone())));
    load(&mut harness, &fresh);
    assert_eq!(count(&fresh, "env:thread", "reviewComments"), 1);
}

#[test]
fn an_answer_only_keeps_its_own_threads_review_comment() {
    let mut harness = Harness::new("env");
    let drafts = Rc::new(ComposerDraftService::new(Rc::new(harness.platform.clone())));
    load(&mut harness, &drafts);
    let asking = ThreadKey {
        environment: key().environment,
        thread: ThreadId("thread-[\"x\",\"y\"]".into()),
    };
    let answer = question_attachment_draft_id(&asking, "request-[", "scope");
    let comment = |file: &str| {
        json!({"id":"r","sectionId":"s","sectionTitle":"S","filePath":file,
            "startIndex":0,"endIndex":0,"rangeLabel":"+1","text":"why","diff":"+a"})
    };
    let normal = drafts.thread_draft_key(&key());
    let asking_draft = drafts.thread_draft_key(&asking);
    drafts
        .update(|document| {
            document["draftsByThreadKey"][&normal] =
                json!({"prompt":"hello","reviewComments":[comment("elsewhere.rs")]});
            document["draftsByThreadKey"][&asking_draft] =
                json!({"prompt":"","reviewComments":[comment("here.rs")]});
            document["draftsByThreadKey"][&answer] =
                json!({"prompt":"see [R](t3-context://v1/review-comment/review-comment_r)"});
            Ok(())
        })
        .unwrap();
    flush(&mut harness, &drafts);
    let fresh = Rc::new(ComposerDraftService::new(Rc::new(harness.platform.clone())));
    load(&mut harness, &fresh);
    assert_eq!(&*fresh.view(&key()).prompt, "hello");
    assert_eq!(count(&fresh, &normal, "reviewComments"), 0);
    assert_eq!(count(&fresh, &asking_draft, "reviewComments"), 1);
}

/// Undo puts the chips back after the prompt was cleared entirely, so storage leaving the whole
/// draft out must not take the records out of memory.
#[test]
fn clearing_the_whole_prompt_keeps_the_records_for_undo() {
    let mut harness = Harness::new("env");
    let runtime = ClientRuntime::new(
        harness.platform.clone(),
        t3_client::ClientStore::default(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        harness.spawner(),
    );
    let drafts = runtime.composer_drafts();
    harness.settle();
    let mut links = Vec::new();
    for (_, link, record) in records() {
        let fragment =
            json!({"version":1,"source":{"environmentId":"env"},"records":[record]}).to_string();
        links.push(
            drafts
                .import_pasted_context(&key(), link, &clipboard_html(link, &fragment))
                .unwrap(),
        );
    }
    let draft = drafts.editor_draft_key(&key());
    let all = links.join(" ");
    drafts.set_prompt(&key(), all.clone(), 0).unwrap();
    flush(&mut harness, &drafts);
    // Select all, delete, and let the autosave run twice, with a reload in between.
    drafts.set_prompt(&key(), String::new(), 0).unwrap();
    assert!(
        !runtime
            .composer_primary_actions(&key())
            .snapshot()
            .has_sendable_content
    );
    for round in 0..2 {
        flush(&mut harness, &drafts);
        load(&mut harness, &drafts);
        for (field, _, _) in records() {
            assert_eq!(count(&drafts, &draft, field), 1, "{field}, round {round}");
        }
        drafts
            .set_prompt_key("env:elsewhere", format!("{round}"), 0)
            .unwrap();
    }
    // Storage holds none of it, so a restart brings nothing back.
    let fresh = Rc::new(ComposerDraftService::new(Rc::new(harness.platform.clone())));
    load(&mut harness, &fresh);
    assert_eq!(&*fresh.view(&key()).prompt, "");
    for (field, _, _) in records() {
        assert_eq!(count(&fresh, &draft, field), 0, "{field}");
    }
    // Undo.
    drafts.set_prompt(&key(), all.clone(), 0).unwrap();
    flush(&mut harness, &drafts);
    let held = drafts.document().borrow()["draftsByThreadKey"][&draft].clone();
    let context = t3_client::thread_views::composer::context_records::outgoing_message_context(
        &held,
        &all,
        true,
        &[],
    )
    .unwrap()
    .unwrap();
    assert_eq!(context.records.len(), 3);
}

/// A draft another window removed is removed here too: only what storage never held is kept.
#[test]
fn a_draft_cleared_elsewhere_is_cleared_here() {
    let mut harness = Harness::new("env");
    let here = Rc::new(ComposerDraftService::new(Rc::new(harness.platform.clone())));
    load(&mut harness, &here);
    here.set_prompt_key("env:thread", "words".into(), 0)
        .unwrap();
    flush(&mut harness, &here);
    let there = Rc::new(ComposerDraftService::new(Rc::new(harness.platform.clone())));
    load(&mut harness, &there);
    there
        .set_prompt_key("env:thread", String::new(), 0)
        .unwrap();
    flush(&mut harness, &there);
    load(&mut harness, &here);
    assert_eq!(&*here.view_key("env:thread").prompt, "");
}

/// A new-thread session nothing points to and holding nothing goes, with its draft.
#[test]
fn a_discarded_new_thread_session_takes_its_draft_with_it() {
    let mut harness = Harness::new("env");
    let drafts = Rc::new(ComposerDraftService::new(Rc::new(harness.platform.clone())));
    load(&mut harness, &drafts);
    drafts
        .update(|document| {
            document["draftThreadsByThreadKey"]["abandoned"] = json!({"threadId":"t",
                "environmentId":"env","projectId":"p","logicalProjectKey":"logical",
                "createdAt":"2026-01-01T00:00:00.000Z","promotedTo":null});
            document["draftsByThreadKey"]["abandoned"] = json!({"prompt":""});
            Ok(())
        })
        .unwrap();
    flush(&mut harness, &drafts);
    let document = drafts.document();
    assert!(
        document.borrow()["draftThreadsByThreadKey"]
            .get("abandoned")
            .is_none()
    );
    assert!(
        document.borrow()["draftsByThreadKey"]
            .get("abandoned")
            .is_none()
    );
}
