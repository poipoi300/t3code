//! An open question's answer is a draft of its own. As on the web, it carries files beside its
//! text, takes pasted context where the answer's send reads it, and shares one attachment limit
//! with the request's other answers.
#![allow(clippy::unwrap_used)]
#[path = "support/fake_server.rs"]
mod fake_server;

use fake_server::{Harness, TestPlatform};
use futures::{FutureExt, channel::oneshot};
use serde_json::{Value, json};
use std::{cell::RefCell, rc::Rc};
use t3_client::{
    composition::ClientRuntime,
    navigation::palette_service::clipboard_html,
    platform::{HostAction, HostReply, HostResource},
    thread_views::composer::{
        attachment_intake::{AttachmentSession, IncomingFile},
        draft_service::ComposerDraftService,
        questions_service::PendingUserInputSession,
        target::ComposerTarget,
    },
    types::{EnvironmentId, ThreadId, ThreadKey},
};
use t3_contracts::base_schemas::RuntimeRequestId;

type Runtime = ClientRuntime<TestPlatform>;

fn key() -> ThreadKey {
    ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("t1".into()),
    }
}

fn request() -> RuntimeRequestId {
    RuntimeRequestId("request".into())
}

/// A paired client whose thread is asking one question per entry of `questions` (none: no
/// question is open), on an environment that takes answer files.
fn asking(questions: &[&str]) -> (Harness, Runtime, PendingUserInputSession<TestPlatform>) {
    let mut h = Harness::new("env");
    h.server()
        .state
        .borrow_mut()
        .extra_methods
        .push(("assets.createUrl", t3_rpc::CallKind::Unary));
    let runtime = ClientRuntime::new(
        h.platform.clone(),
        t3_client::ClientStore::default(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        h.spawner(),
    );
    h.run(runtime.pair(t3_client::connection::PairingInput {
        pairing_url: Some(format!("{}/pair#token=pairing-token", fake_server::ORIGIN)),
        ..Default::default()
    }))
    .unwrap();
    runtime.open_thread(&key());
    h.settle();
    let environment = key().environment;
    let snapshot = runtime.store().snapshot();
    let generation = snapshot.environments[&environment].session;
    let mut config = snapshot.environments[&environment]
        .config
        .as_deref()
        .unwrap()
        .clone();
    config.environment.capabilities.question_attachments = Some(true);
    config.environment.capabilities.file_attachments = Some(
        t3_contracts::environment::ExecutionEnvironmentCapabilitiesFileAttachments {
            max_upload_bytes: 1 << 20,
        },
    );
    assert!(runtime.store().set_config(&environment, generation, config));
    let at = "2026-01-01T00:00:00.000Z";
    let questions = questions
        .iter()
        .map(|id| {
            json!({"id":id,"header":id,"question":format!("Which {id}?"),
                "options":[{"label":"First","description":"First","value":"a"}]})
        })
        .collect::<Vec<_>>();
    runtime.store().update_thread(&key(), generation, |thread| {
        if questions.is_empty() {
            return false;
        }
        let projection = Rc::make_mut(thread.projection.as_mut().unwrap());
        projection.runtime_requests.push(
            serde_json::from_value(json!({"id":"request","nodeId":"node","providerTurnId":null,
                "nativeRequestRef":null,"kind":"user_input","status":"pending",
                "responseCapability":{"type":"live","providerSessionId":"session"},
                "createdAt":at,"resolvedAt":null}))
            .unwrap(),
        );
        projection.turn_items.push(
            serde_json::from_value(json!({"type":"user_input_request","id":"input-item",
                "threadId":"t1","runId":null,"nodeId":"node","providerThreadId":null,
                "providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"ordinal":0,
                "status":"running","title":null,"startedAt":null,"completedAt":null,
                "updatedAt":at,"requestId":"request","questions":questions}))
            .unwrap(),
        );
        true
    });
    let session = runtime.pending_user_input(&key());
    assert!(session.view().is_none_or(|view| !view.disabled));
    h.settle();
    (h, runtime, session)
}

fn question_target(session: &PendingUserInputSession<TestPlatform>) -> ComposerTarget {
    ComposerTarget::Draft {
        draft_id: session.view().unwrap().question_draft_key.clone(),
        environment_id: Some(key().environment),
    }
}

fn question_key(session: &PendingUserInputSession<TestPlatform>) -> String {
    session.view().unwrap().question_draft_key.clone()
}

fn prompt(runtime: &Runtime, draft: &str) -> String {
    runtime.composer_drafts().view_key(draft).prompt.to_string()
}

fn count(runtime: &Runtime, draft: &str, field: &str) -> usize {
    runtime.composer_drafts().document().borrow()["draftsByThreadKey"][draft][field]
        .as_array()
        .map_or(0, Vec::len)
}

fn bytes(name: &str, mime: &str, data: &[u8]) -> IncomingFile {
    IncomingFile {
        name: name.into(),
        mime: mime.into(),
        bytes: data.to_vec(),
        source: None,
        insertion: None,
    }
}

/// A one pixel PNG header; the width tells copies apart.
fn png(width: u8) -> Vec<u8> {
    let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13];
    png.extend_from_slice(b"IHDR");
    png.extend_from_slice(&[0, 0, 0, width, 0, 0, 0, 1]);
    png.extend(std::iter::repeat_n(0, usize::from(width)));
    png
}

fn resource(name: &str) -> HostResource {
    HostResource {
        handle: format!("drop:{name}"),
        name: name.into(),
        mime: "application/pdf".into(),
    }
}

/// Answers the host's reads of dropped files.
fn serve_resources(h: &Harness) {
    *h.platform.cloud_session.borrow_mut() = Some(Rc::new(|action| match action {
        HostAction::ReadResource { .. } => {
            Some(async { Ok(HostReply::Bytes(b"%PDF-1".to_vec())) }.boxed_local())
        }
        _ => None,
    }));
}

/// Every way a file reaches a draft: a folded paste, a picked or pasted file, a dropped one and
/// an image.
fn attach_each_kind(h: &mut Harness, session: &AttachmentSession) {
    serve_resources(h);
    let folded = session
        .prepare_text_paste(&"word ".repeat(8_000), false, Some((0, 0)), true)
        .unwrap()
        .unwrap();
    let (a, b, c, d) = (
        session.clone(),
        session.clone(),
        session.clone(),
        session.clone(),
    );
    h.run(async move { a.intake_bytes(vec![folded]).await.unwrap() });
    h.run(async move {
        b.intake_bytes(vec![bytes("spec.pdf", "application/pdf", b"%PDF")])
            .await
            .unwrap()
    });
    h.run(async move { c.intake(vec![resource("drop.pdf")]).await.unwrap() });
    h.run(async move {
        d.intake_bytes(vec![bytes("shot.png", "image/png", &png(2))])
            .await
            .unwrap()
    });
    assert_eq!(session.items().len(), 4, "{:?}", session.items().len());
}

/// Marks the draft's attachments as uploaded under new ids, which the server confirms.
fn uploaded(h: &mut Harness, runtime: &Runtime, draft: &str) {
    runtime
        .composer_drafts()
        .update(|document| {
            let draft = &mut document["draftsByThreadKey"][draft];
            let all = ["images", "files"]
                .into_iter()
                .flat_map(|field| draft[field].as_array().into_iter().flatten())
                .cloned()
                .collect::<Vec<_>>();
            draft["files"] = all
                .iter()
                .enumerate()
                .map(|(index, file)| {
                    json!({"type":"file","id":format!("done-{index}"),"name":file["name"],
                        "mimeType":file["mimeType"],"sizeBytes":file["sizeBytes"],"file":null,
                        "uploadedAttachmentId":format!("up-{index}"),"uploadEnvironmentId":"env"})
                })
                .collect();
            draft["images"] = json!([]);
            draft["persistedAttachments"] = json!([]);
            for index in 0..all.len() {
                h.server()
                    .state
                    .borrow_mut()
                    .rpc_script
                    .entry("assets.createUrl".into())
                    .or_default()
                    .push_back(Ok(
                        json!({"relativeUrl":format!("/asset/{index}"),"expiresAt":10000}),
                    ));
            }
            Ok(())
        })
        .unwrap();
    h.settle();
}

fn answer(
    h: &mut Harness,
    session: &PendingUserInputSession<TestPlatform>,
    question: &str,
) -> Value {
    h.server()
        .state
        .borrow_mut()
        .rpc_script
        .entry("orchestration.dispatchCommand".into())
        .or_default()
        .push_back(Ok(json!({"sequence":2})));
    session.advance(&request(), question).unwrap();
    h.settle();
    h.server()
        .state
        .borrow()
        .rpc_calls
        .iter()
        .rev()
        .find(|(method, _)| method == "orchestration.dispatchCommand")
        .unwrap()
        .1
        .clone()
}

#[test]
fn an_answers_files_stay_beside_the_answer_and_keep_its_chosen_option() {
    let (mut h, runtime, session) = asking(&["scope"]);
    session.toggle_option(&request(), "scope", "a").unwrap();
    let draft = question_key(&session);
    let attachments = runtime
        .composer_attachments(&question_target(&session))
        .unwrap();
    attach_each_kind(&mut h, &attachments);
    assert_eq!(prompt(&runtime, &draft), "");
    let view = session.view().unwrap();
    assert_eq!(view.selected_option_values, vec!["a"]);
    assert!(!view.using_custom_answer);

    // A restart brings the files back, still beside the answer.
    let drafts = runtime.composer_drafts();
    let flushing = drafts.clone();
    h.run(async move { flushing.flush().await.unwrap() });
    let fresh = Rc::new(ComposerDraftService::new(Rc::new(h.platform.clone())));
    let loading = fresh.clone();
    h.run(async move { loading.load().await.unwrap() });
    assert_eq!(&*fresh.view_key(&draft).prompt, "");

    uploaded(&mut h, &runtime, &draft);
    let command = answer(&mut h, &session, "scope");
    assert_eq!(command["answers"]["scope"], "a");
    assert_eq!(
        command["attachmentsByQuestionId"]["scope"]
            .as_array()
            .map(Vec::len),
        Some(4),
        "{command}"
    );
}

#[test]
fn an_answer_in_words_keeps_only_its_words_when_files_join() {
    let (mut h, runtime, session) = asking(&["scope"]);
    let draft = question_key(&session);
    runtime
        .composer_drafts()
        .set_prompt(&key(), "because".into(), 7)
        .unwrap();
    let attachments = runtime
        .composer_attachments(&question_target(&session))
        .unwrap();
    attach_each_kind(&mut h, &attachments);
    assert_eq!(prompt(&runtime, &draft), "because");
    uploaded(&mut h, &runtime, &draft);
    assert_eq!(
        answer(&mut h, &session, "scope")["answers"]["scope"],
        "because"
    );
}

/// The message composer still shows what it attaches.
#[test]
fn a_message_still_gets_its_files_chips() {
    let (mut h, runtime, _) = asking(&[]);
    let attachments = runtime
        .composer_attachments(&ComposerTarget::Thread(key()))
        .unwrap();
    runtime
        .composer_drafts()
        .set_prompt(&key(), "see".into(), 3)
        .unwrap();
    attach_each_kind(&mut h, &attachments);
    let draft = runtime.composer_drafts().thread_draft_key(&key());
    let text = prompt(&runtime, &draft);
    assert_eq!(text.matches("](t3-context://v1/file/").count(), 3, "{text}");
    assert_eq!(
        text.matches("](t3-context://v1/image/").count(),
        1,
        "{text}"
    );
}

fn link(kind: &str, id: &str) -> String {
    format!("[{kind}](t3-context://v1/{kind}/{id})")
}

fn terminal() -> Value {
    json!({"version":1,"kind":"terminal","contextId":"terminal_t","label":"T",
        "terminalId":"term-1","terminalLabel":"Shell","lineStart":1,"lineEnd":1,"text":"ls"})
}

fn review(comment: &str) -> Value {
    json!({"version":1,"kind":"review-comment","contextId":"review-comment_r","label":"R",
        "sectionId":"s","sectionTitle":"S","filePath":"a.rs","startIndex":0,"endIndex":0,
        "rangeLabel":"+1","text":comment,"diff":"+a"})
}

fn annotation() -> Value {
    json!({"version":1,"kind":"preview-annotation","contextId":"preview-annotation_p",
        "label":"Note","annotationId":"p","pageUrl":"https://example.com","pageTitle":null,
        "comment":"widen","targetSummary":"","styleChanges":[],"styleChangeDetails":[]})
}

fn thread() -> Value {
    json!({"version":1,"kind":"thread","contextId":"thread_other","label":"Other",
        "environmentId":"env","threadId":"other","title":"Other"})
}

fn machine() -> Value {
    json!({"version":1,"kind":"environment","contextId":"environment_box","label":"Box",
        "environmentId":"box"})
}

/// Pastes `records`, each with a link to it, as the editor writes the paste.
fn paste_records(runtime: &Runtime, records: &[Value]) -> String {
    let text = records
        .iter()
        .map(|record| {
            link(
                record["kind"].as_str().unwrap(),
                record["contextId"].as_str().unwrap(),
            )
        })
        .collect::<Vec<_>>()
        .join(" ");
    let fragment =
        json!({"version":1,"source":{"environmentId":"env"},"records":records}).to_string();
    let drafts = runtime.composer_drafts();
    let pasted = drafts
        .import_pasted_context(&key(), &text, &clipboard_html(&text, &fragment))
        .unwrap();
    drafts
        .set_prompt(&key(), pasted.clone(), pasted.len())
        .unwrap();
    pasted
}

/// The context ids the answer's editor resolves.
fn answer_chips(runtime: &Runtime, session: &PendingUserInputSession<TestPlatform>) -> Vec<String> {
    runtime
        .composer_chips(question_target(session))
        .answering(key())
        .snapshot()
        .unwrap()
        .records
        .keys()
        .cloned()
        .collect()
}

fn ids(runtime: &Runtime, draft: &str) -> Vec<(&'static str, usize)> {
    [
        "terminalContexts",
        "reviewComments",
        "previewAnnotations",
        "threadContexts",
        "environmentContexts",
    ]
    .map(|field| (field, count(runtime, draft, field)))
    .into_iter()
    .filter(|(_, count)| *count > 0)
    .collect()
}

#[test]
fn context_pasted_into_an_answer_goes_where_the_answers_send_reads_it() {
    let (mut h, runtime, session) = asking(&["scope"]);
    let drafts = runtime.composer_drafts();
    let thread_draft = drafts.thread_draft_key(&key());
    let draft = question_key(&session);
    paste_records(
        &runtime,
        &[terminal(), review("why"), annotation(), thread(), machine()],
    );
    assert_eq!(
        ids(&runtime, &thread_draft),
        [
            ("terminalContexts", 1),
            ("reviewComments", 1),
            ("previewAnnotations", 1)
        ]
    );
    assert_eq!(ids(&runtime, &draft), [("threadContexts", 1)]);
    // What shows as resolved is exactly what is expanded below.
    assert_eq!(
        answer_chips(&runtime, &session),
        [
            "preview-annotation_p",
            "review-comment_r",
            "thread_thread_other"
        ]
        .map(|id| id.replace("thread_thread_", "thread_"))
    );

    // A restart keeps what the answer names.
    let flushing = drafts.clone();
    h.run(async move { flushing.flush().await.unwrap() });
    let fresh = Rc::new(ComposerDraftService::new(Rc::new(h.platform.clone())));
    let loading = fresh.clone();
    h.run(async move { loading.load().await.unwrap() });
    for (draft, field) in [
        (&thread_draft, "reviewComments"),
        (&thread_draft, "previewAnnotations"),
        (&draft, "threadContexts"),
    ] {
        assert_eq!(
            fresh.document().borrow()["draftsByThreadKey"][draft.as_str()][field]
                .as_array()
                .map(Vec::len),
            Some(1),
            "{field}"
        );
    }

    let sent = answer(&mut h, &session, "scope")["answers"]["scope"]
        .as_str()
        .unwrap()
        .to_owned();
    for expanded in ["review-comment", "preview-annotation", "thread"] {
        assert!(
            !sent.contains(&format!("](t3-context://v1/{expanded}/")),
            "{expanded}: {sent}"
        );
    }
    assert!(sent.contains("why") && sent.contains("widen"), "{sent}");
    assert!(sent.contains("t3-thread://v2/env/other"), "{sent}");
    // No answer carries terminal output or a machine: their chips did not resolve, and the links
    // go as written.
    assert!(sent.contains(&link("terminal", "terminal_t")), "{sent}");
    assert!(
        sent.contains(&link("environment", "environment_box")),
        "{sent}"
    );
}

#[test]
fn a_paste_into_an_answer_checks_both_drafts_for_what_they_hold() {
    let (_h, runtime, session) = asking(&["scope"]);
    let drafts = runtime.composer_drafts();
    let thread_draft = drafts.thread_draft_key(&key());
    let draft = question_key(&session);
    // The thread's draft already holds another comment under the same id, and the same thread.
    drafts
        .update(|document| {
            document["draftsByThreadKey"][&thread_draft] = json!({"prompt":"",
                "reviewComments":[{"id":"r","sectionId":"s","sectionTitle":"S",
                    "filePath":"a.rs","startIndex":0,"endIndex":0,"rangeLabel":"+1",
                    "text":"mine","diff":"+a"}],
                "threadContexts":[thread()]});
            Ok(())
        })
        .unwrap();
    let pasted = paste_records(&runtime, &[review("theirs"), thread()]);
    // The held comment is kept and the pasted one takes a new id.
    assert_eq!(count(&runtime, &thread_draft, "reviewComments"), 2);
    assert!(
        !pasted.contains("review-comment/review-comment_r)"),
        "{pasted}"
    );
    // The answer reads its own thread records, so the thread's copy does not stand in.
    assert_eq!(count(&runtime, &draft, "threadContexts"), 1);
    assert_eq!(count(&runtime, &thread_draft, "threadContexts"), 1);

    // Pasting the same again adds nothing.
    paste_records(&runtime, &[review("theirs"), thread()]);
    assert_eq!(count(&runtime, &thread_draft, "reviewComments"), 2);
    assert_eq!(count(&runtime, &draft, "threadContexts"), 1);
}

#[test]
fn a_displaced_answer_keeps_its_thread_even_when_the_thread_draft_holds_the_id() {
    for live in [false, true] {
        let (mut h, runtime, session) = asking(&["scope"]);
        let drafts = runtime.composer_drafts();
        let normal = drafts.thread_draft_key(&key());
        drafts
            .update(|document| {
                document["draftsByThreadKey"][&normal] = json!({
                    "prompt": link("thread", "thread_other"), "threadContexts": [thread()]
                });
                Ok(())
            })
            .unwrap();
        if !live {
            drafts.set_prompt_key(&normal, String::new(), 0).unwrap();
            let flushing = drafts.clone();
            h.run(async move { flushing.flush().await.unwrap() });
            assert_eq!(count(&runtime, &normal, "threadContexts"), 1);
        }
        let mut pasted = thread();
        pasted["threadId"] = json!("public-docs");
        paste_records(&runtime, &[pasted]);
        session.toggle_option(&request(), "scope", "a").unwrap();

        let sent = sent_threads(&runtime, &normal);
        let expected = if live {
            vec!["other", "public-docs"]
        } else {
            vec!["public-docs"]
        };
        assert_eq!(sent, expected, "live thread chip: {live}");
    }
}

#[test]
fn interrupted_sibling_answers_keep_both_threads_with_colliding_clipboard_ids() {
    let (_h, runtime, session) = asking(&["scope", "next"]);
    paste_records(&runtime, &[thread()]);
    session.advance(&request(), "scope").unwrap();
    assert_eq!(session.view().unwrap().question_index, 1);
    let mut pasted = thread();
    pasted["threadId"] = json!("public-docs");
    paste_records(&runtime, &[pasted]);
    let store = runtime.store();
    let generation = store.snapshot().environments[&key().environment].session;
    store.update_thread(&key(), generation, |thread| {
        Rc::make_mut(thread.projection.as_mut().unwrap())
            .runtime_requests
            .clear();
        true
    });
    assert!(session.view().is_none());
    let normal = runtime.composer_drafts().thread_draft_key(&key());
    assert_eq!(sent_threads(&runtime, &normal), ["other", "public-docs"]);
}

fn sent_threads(runtime: &Runtime, normal: &str) -> Vec<String> {
    use t3_client::thread_views::composer::context_records::outgoing_message_context;

    let document = runtime.composer_drafts().document();
    let document = document.borrow();
    let draft = &document["draftsByThreadKey"][normal];
    let sent = outgoing_message_context(draft, draft["prompt"].as_str().unwrap(), true, &[])
        .unwrap()
        .unwrap();
    let raw = serde_json::to_value(sent).unwrap();
    let mut threads: Vec<_> = raw["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|record| record["threadId"].as_str().unwrap().to_owned())
        .collect();
    threads.sort_unstable();
    threads
}

#[test]
fn an_answers_chips_resolve_nothing_its_send_would_leave_as_a_link() {
    let (mut h, runtime, session) = asking(&["scope"]);
    let drafts = runtime.composer_drafts();
    let thread_draft = drafts.thread_draft_key(&key());
    drafts
        .update(|document| {
            let mut held = terminal();
            held["id"] = json!("t");
            document["draftsByThreadKey"][&thread_draft] = json!({"prompt":"",
                "terminalContexts":[held],"environmentContexts":[machine()],
                "threadContexts":[thread()]});
            Ok(())
        })
        .unwrap();
    let attachments = runtime
        .composer_attachments(&question_target(&session))
        .unwrap();
    attach_each_kind(&mut h, &attachments);
    let chips = runtime
        .composer_chips(question_target(&session))
        .answering(key())
        .snapshot()
        .unwrap();
    assert!(chips.records.is_empty(), "{:?}", chips.records.keys());
    assert!(chips.draft_attachments.is_empty());
}

fn fill(runtime: &Runtime, draft: &str, files: usize) {
    runtime
        .composer_drafts()
        .update(|document| {
            document["draftsByThreadKey"][draft] = json!({"prompt":"", "files":(0..files)
                .map(|index| json!({"type":"file","id":format!("{draft}-{index}"),
                    "name":format!("{index}.txt"),"mimeType":"text/plain","sizeBytes":1}))
                .collect::<Vec<_>>()});
            Ok(())
        })
        .unwrap();
}

#[test]
fn the_questions_of_a_request_share_its_attachment_limit() {
    let (mut h, runtime, session) = asking(&["scope", "next"]);
    let first = question_key(&session);
    session.toggle_option(&request(), "scope", "a").unwrap();
    session.advance(&request(), "scope").unwrap();
    let second = question_key(&session);
    assert_ne!(first, second);
    let attachments = runtime
        .composer_attachments(&question_target(&session))
        .unwrap();
    fill(&runtime, &first, 99);
    assert_eq!(attachments.remaining_slots(), 1);
    let intake = attachments.clone();
    let result = h.run(async move {
        intake
            .intake_bytes(vec![
                bytes("a.txt", "text/plain", b"a"),
                bytes("b.txt", "text/plain", b"b"),
            ])
            .await
    });
    assert!(result.is_err());
    assert_eq!(attachments.items().len(), 1);
    assert_eq!(attachments.remaining_slots(), 0);
    assert!(
        attachments
            .prepare_text_paste(&"word ".repeat(8_000), false, None, true)
            .unwrap()
            .is_none(),
        "a full request keeps the paste as text"
    );

    // Another thread's drafts and the thread's own do not count.
    let elsewhere = runtime
        .composer_attachments(&ComposerTarget::Thread(key()))
        .unwrap();
    assert_eq!(elsewhere.remaining_slots(), 100);
}

/// The limit holds for a file still being read when another answer takes the last slot.
#[test]
fn a_slot_taken_while_a_file_is_read_is_not_taken_twice() {
    for (name, mime, data) in [
        ("late.pdf", "application/pdf", b"%PDF".to_vec()),
        ("late.png", "image/png", png(3)),
    ] {
        let (mut h, runtime, session) = asking(&["scope", "next"]);
        let first = question_key(&session);
        session.toggle_option(&request(), "scope", "a").unwrap();
        session.advance(&request(), "scope").unwrap();
        let second = question_key(&session);
        fill(&runtime, &first, 99);
        let attachments = runtime
            .composer_attachments(&question_target(&session))
            .unwrap();
        let (release, held) = oneshot::channel::<()>();
        let held = Rc::new(RefCell::new(Some(held)));
        *h.platform.cloud_session.borrow_mut() = Some(Rc::new(move |action| match action {
            HostAction::ReadResource { .. } => {
                let held = held.borrow_mut().take()?;
                let data = data.clone();
                Some(
                    async move {
                        let _ = held.await;
                        Ok(HostReply::Bytes(data))
                    }
                    .boxed_local(),
                )
            }
            _ => None,
        }));
        let done = Rc::new(RefCell::new(None));
        let (intake, output) = (attachments.clone(), done.clone());
        let late = HostResource {
            handle: "late".into(),
            name: name.into(),
            mime: mime.into(),
        };
        h.spawn(async move {
            *output.borrow_mut() = Some(intake.intake(vec![late]).await);
        });
        h.settle();
        fill(&runtime, &first, 100);
        release.send(()).unwrap();
        h.settle();
        assert!(done.borrow().as_ref().unwrap().is_err(), "{name}");
        assert_eq!(count(&runtime, &second, "files"), 0, "{name}");
        assert_eq!(count(&runtime, &second, "images"), 0, "{name}");
    }
}
