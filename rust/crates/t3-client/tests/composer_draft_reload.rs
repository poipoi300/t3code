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
    drafts
        .set_prompt_key("env:thread:question-1", answer.into(), 0)
        .unwrap();
    drafts.document().borrow_mut()["draftsByThreadKey"]["env:thread"]["reviewComments"] =
        json!([comment]);
    flush(&mut harness, &drafts);
    let fresh = Rc::new(ComposerDraftService::new(Rc::new(harness.platform.clone())));
    load(&mut harness, &fresh);
    assert_eq!(count(&fresh, "env:thread", "reviewComments"), 1);
}
