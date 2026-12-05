#![allow(clippy::unwrap_used)]
#[path = "support/fake_server.rs"]
mod fake_server;

use fake_server::Harness;
use futures::{FutureExt, StreamExt};
use serde_json::json;
use std::rc::Rc;
use t3_client::{
    platform::{Storage, StorageArea, StorageWrite},
    thread_views::{
        composer::draft_service::ComposerDraftService,
        drafts::{DraftFormat, SavedDraftDocument, storage_key},
    },
    types::{EnvironmentId, ThreadId, ThreadKey},
};

fn key() -> ThreadKey {
    ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("thread".into()),
    }
}

type HeldRead = (
    t3_client::platform::StorageKey,
    futures::channel::oneshot::Receiver<()>,
);

#[derive(Clone)]
struct RefusingWrites {
    inner: fake_server::TestPlatform,
    namespace: Rc<std::cell::RefCell<Option<String>>>,
    held_read: Rc<std::cell::RefCell<Option<HeldRead>>>,
    held_yield: Rc<std::cell::RefCell<Option<futures::channel::oneshot::Receiver<()>>>>,
}
impl Storage for RefusingWrites {
    fn get(
        &self,
        area: StorageArea,
        key: t3_client::platform::StorageKey,
    ) -> t3_client::platform::HostFuture<'_, Option<Vec<u8>>> {
        let held = self
            .held_read
            .borrow()
            .as_ref()
            .is_some_and(|(expected, _)| *expected == key);
        if held {
            let (_, ready) = self.held_read.borrow_mut().take().unwrap();
            return async move {
                ready
                    .await
                    .map_err(|_| t3_client::platform::PlatformError::Cancelled)?;
                self.inner.get(area, key).await
            }
            .boxed_local();
        }
        self.inner.get(area, key)
    }
    fn write(
        &self,
        area: StorageArea,
        writes: Vec<StorageWrite>,
    ) -> t3_client::platform::HostFuture<'_, ()> {
        self.inner.write(area, writes)
    }
    fn list(
        &self,
        area: StorageArea,
        namespace: String,
    ) -> t3_client::platform::HostFuture<'_, Vec<t3_client::platform::StorageKey>> {
        self.inner.list(area, namespace)
    }
    fn transaction(
        &self,
        transaction: t3_client::platform::StorageTransaction,
    ) -> t3_client::platform::HostFuture<'_, bool> {
        if transaction
            .ordinary
            .iter()
            .any(|write| self.namespace.borrow().as_ref() == Some(&write.key.namespace))
        {
            return async {
                Err(t3_client::platform::PlatformError::Storage(
                    "disk full".into(),
                ))
            }
            .boxed_local();
        }
        self.inner.transaction(transaction)
    }
}
impl t3_client::platform::Platform for RefusingWrites {
    fn now_epoch_ms(&self) -> u64 {
        self.inner.now_epoch_ms()
    }
    fn monotonic_ms(&self) -> u64 {
        self.inner.monotonic_ms()
    }
    fn random_bytes(&self, length: usize) -> Result<Vec<u8>, t3_client::platform::PlatformError> {
        self.inner.random_bytes(length)
    }
    fn sleep(&self, milliseconds: u64) -> futures::future::LocalBoxFuture<'_, ()> {
        self.inner.sleep(milliseconds)
    }
    fn yield_to_host(&self) -> futures::future::LocalBoxFuture<'_, ()> {
        if let Some(held) = self.held_yield.borrow_mut().take() {
            return async move {
                let _ = held.await;
            }
            .boxed_local();
        }
        self.inner.yield_to_host()
    }
    fn events(
        &self,
    ) -> futures::stream::LocalBoxStream<'static, t3_client::platform::PlatformEvent> {
        self.inner.events()
    }
    fn http(
        &self,
        request: t3_client::platform::HttpRequest,
    ) -> t3_client::platform::HostFuture<'_, t3_client::platform::HttpResponse> {
        self.inner.http(request)
    }
    fn websocket(
        &self,
        request: t3_client::platform::SocketRequest,
    ) -> t3_client::platform::HostFuture<'_, Box<dyn t3_client::platform::WebSocket>> {
        self.inner.websocket(request)
    }
    fn host(
        &self,
        action: t3_client::platform::HostAction,
    ) -> t3_client::platform::HostFuture<'_, t3_client::platform::HostReply> {
        self.inner.host(action)
    }
}

#[test]
fn stash_write_failure_never_clears_and_restore_retry_does_not_duplicate_text() {
    use t3_client::thread_views::composer::{stash_service, target::ComposerTarget};
    let mut h = Harness::new("env");
    let namespace = Rc::new(std::cell::RefCell::new(None));
    let platform = RefusingWrites {
        inner: h.platform.clone(),
        namespace: namespace.clone(),
        held_read: Default::default(),
        held_yield: Default::default(),
    };
    let runtime = t3_client::composition::ClientRuntime::new(
        platform,
        t3_client::ClientStore::default(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        h.spawner(),
    );
    let stash = runtime.prompt_stash(ComposerTarget::Thread(key()));
    h.settle();
    let drafts = runtime.composer_drafts();
    drafts.set_prompt(&key(), "saved".into(), 5).unwrap();
    *namespace.borrow_mut() = Some("prompt-stash".into());
    assert!(h.run(stash.stash_current()).is_err());
    assert_eq!(&*drafts.view(&key()).prompt, "saved");
    assert!(stash.snapshot().entries.is_empty());
    *namespace.borrow_mut() = None;
    h.run(stash.stash_current()).unwrap();
    let entry = stash.snapshot().entries[0].clone();
    drafts.set_prompt(&key(), "newer".into(), 5).unwrap();
    *namespace.borrow_mut() = Some(storage_key(DraftFormat::Web).namespace);
    assert!(h.run(stash.restore(entry.id.clone()).unwrap()).is_err());
    let storage = h.platform.clone();
    let stored = h
        .run(async move {
            storage
                .get(StorageArea::Ordinary, stash_service::storage_key())
                .await
        })
        .unwrap()
        .unwrap();
    assert!(String::from_utf8(stored).unwrap().contains(&entry.id));
    assert_eq!(&*drafts.view(&key()).prompt, "newer\n\nsaved");
    *namespace.borrow_mut() = None;
    h.run(stash.restore(entry.id.clone()).unwrap()).unwrap();
    assert_eq!(&*drafts.view(&key()).prompt, "newer\n\nsaved");
    assert!(stash.snapshot().entries.is_empty());
}

#[test]
fn canonical_draft_chips_and_stash_import_preserve_payloads_and_rewrite_colliding_ids() {
    use t3_client::thread_views::composer::context_records::{
        draft_chip_records, import_records, rewrite_references,
    };
    let h = Harness::new("env");
    let original = json!({"terminalContexts":[{"id":"term","threadId":"thread","terminalId":"terminal","terminalLabel":"Terminal","lineStart":1,"lineEnd":2,"text":"first\r\nsecond\n"}]});
    let records = draft_chip_records(&original).unwrap();
    let terminal = records.get("terminal_term").unwrap();
    assert_eq!(
        serde_json::to_value(terminal).unwrap()["text"],
        "first\nsecond"
    );
    let mut document = json!({"draftsByThreadKey":{"env:thread":original},"draftThreadsByThreadKey":{},"logicalProjectDraftThreadKeyByLogicalProjectKey":{}});
    // The draft already holds this one: it is named, not added again.
    let kept = import_records(
        &h.platform,
        &mut document,
        "env:thread",
        Some(&key()),
        std::slice::from_ref(terminal),
        &[],
    )
    .unwrap();
    assert_eq!(kept["terminal_term"], "terminal_term");
    assert_eq!(
        document["draftsByThreadKey"]["env:thread"]["terminalContexts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let mut changed = serde_json::to_value(terminal).unwrap();
    changed["text"] = json!("different excerpt");
    changed["lineStart"] = json!(3);
    changed["lineEnd"] = json!(4);
    let changed = serde_json::from_value(changed).unwrap();
    let rewritten = import_records(
        &h.platform,
        &mut document,
        "env:thread",
        Some(&key()),
        &[changed],
        &[],
    )
    .unwrap();
    assert_ne!(rewritten["terminal_term"], "terminal_term");
    let prompt = rewrite_references(
        "🦀 [Terminal](t3-context://v1/terminal/terminal_term) ",
        &rewritten,
    );
    assert!(prompt.starts_with("🦀 [Terminal]"));
    assert!(prompt.contains(&rewritten["terminal_term"]));
    assert_eq!(
        document["draftsByThreadKey"]["env:thread"]["terminalContexts"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn outgoing_context_preserves_source_order_binds_attachments_and_uses_contract_limits() {
    use t3_client::thread_views::{
        composer::context_records::outgoing_message_context, outbox::DraftAttachment,
    };
    let citation = json!({"version":1,"environmentId":"env","threadId":"thread","messageId":"message","text":"quote","start":0,"end":5,"prefix":"","suffix":""});
    let mut captured = json!({
        "terminalContexts":[
            {"id":"z","terminalId":"terminal","terminalLabel":"Terminal","lineStart":1,"lineEnd":2,"text":"first\r\nsecond\n"},
            {"id":"a","terminalId":"terminal","terminalLabel":"Terminal","lineStart":3,"lineEnd":3,"text":"last"},
            {"id":"empty","terminalId":"terminal","terminalLabel":"Terminal","lineStart":4,"lineEnd":4,"text":"\n"}
        ],
        "reviewComments":[{"id":"review","sectionId":"working","sectionTitle":"Working tree","filePath":"file.rs","startIndex":0,"endIndex":0,"rangeLabel":"Line 1","text":"Check this","diff":"-old\n+new"}],
        "threadContexts":[{"version":1,"kind":"thread","contextId":"thread_other","label":"Linked","title":"Linked","threadId":"other","environmentId":"env"}],
        "environmentContexts":[{"version":1,"kind":"environment","contextId":"environment_peer","label":"Peer","environmentId":"peer"}],
        "replyTo":{"version":1,"kind":"response","contextId":"response_message","label":"Response","citation":citation,"itemId":"item"},
        "previewAnnotations":[{"id":"shot","pageUrl":"https://example.com","pageTitle":null,"comment":"Fix this","elements":[],"regions":[],"strokes":[],"styleChanges":[],"screenshot":null,"createdAt":"2026-01-01T00:00:00.000Z"}]
    });
    let attachments = vec![
        DraftAttachment::decode(json!({"type":"image","id":"shot","name":"shot.png","mimeType":"image/png","sizeBytes":3,"previewUri":"data:image/png;base64,AQID","dataUrl":"data:image/png;base64,AQID"})).unwrap(),
        DraftAttachment::decode(json!({"type":"file","id":"file","name":"answer.txt","mimeType":"text/plain","sizeBytes":4,"fileUri":"opaque","uploadedAttachmentId":"uploaded-file","uploadEnvironmentId":"env"})).unwrap(),
    ];
    // Only what a chip of the prompt shows goes with it.
    let environments = (0..=t3_contracts::composer_context::COMPOSER_CONTEXT_MAX_RECORDS)
        .map(|index| format!("[E](t3-context://v1/environment/environment_e{index})"))
        .collect::<Vec<_>>()
        .join(" ");
    let prompt = [
        ("terminal", "terminal_z"),
        ("terminal", "terminal_a"),
        ("terminal", "terminal_empty"),
        ("review-comment", "review-comment_review"),
        ("thread", "thread_other"),
        ("environment", "environment_peer"),
        ("preview-annotation", "preview-annotation_shot"),
    ]
    .map(|(kind, id)| format!("[Chip](t3-context://v1/{kind}/{id})"))
    .join(" ");
    let send = |captured: &serde_json::Value, attachments: &[DraftAttachment]| {
        outgoing_message_context(captured, &prompt, true, attachments)
    };
    let context = serde_json::to_value(send(&captured, &attachments).unwrap().unwrap()).unwrap();
    let records = context["records"].as_array().unwrap();
    assert_eq!(
        records
            .iter()
            .map(|record| record["contextId"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec![
            "terminal_z",
            "terminal_a",
            "review-comment_review",
            "thread_other",
            "environment_peer",
            "response_message",
            "preview-annotation_shot",
            "image_shot",
            "file_file"
        ]
    );
    assert_eq!(records[0]["text"], "first\nsecond");
    assert_eq!(records[6]["screenshotContextId"], "image_shot");
    assert_eq!(records[7]["attachmentId"], "shot");
    assert_eq!(records[8]["attachmentId"], "file");
    let unbound = serde_json::to_value(send(&captured, &[]).unwrap().unwrap()).unwrap();
    assert!(unbound["records"][6].get("screenshotContextId").is_none());
    assert!(send(&json!({}), &[]).unwrap().is_none());
    let duplicate = captured["threadContexts"][0].clone();
    captured["threadContexts"]
        .as_array_mut()
        .unwrap()
        .push(duplicate);
    assert!(send(&captured, &[]).is_err());
    let records = (0..=t3_contracts::composer_context::COMPOSER_CONTEXT_MAX_RECORDS).map(|index| json!({"version":1,"kind":"environment","contextId":format!("environment_e{index}"),"label":"Environment","environmentId":format!("e{index}")})).collect::<Vec<_>>();
    let over = json!({"environmentContexts":records});
    assert!(outgoing_message_context(&over, &environments, true, &[]).is_err());
}

#[test]
fn citation_comments_guard_source_preserve_drafts_before_rewrite_and_undo_inserted_spaces() {
    use t3_client::thread_views::composer::{
        citation_comments::{CitationInsertedSpaces, ComposerCitationCommentContext},
        citations,
    };
    let mut h = Harness::new("env");
    let drafts = Rc::new(ComposerDraftService::new(Rc::new(h.platform.clone())));
    let load = drafts.clone();
    h.run(async move {
        load.load().await.unwrap();
    });
    let citation=serde_json::from_value(json!({"version":1,"environmentId":"env","threadId":"thread","messageId":"message","text":"quote","start":0,"end":5,"prefix":"","suffix":""})).unwrap();
    let source = citations::serialize(&citation);
    let prompt = format!("🦀 {source} ");
    drafts
        .set_prompt(&key(), prompt.clone(), prompt.encode_utf16().count())
        .unwrap();
    let context = ComposerCitationCommentContext::new(drafts.clone(), key());
    context
        .open(
            "node".into(),
            3,
            Some("anchor".into()),
            Some(CitationInsertedSpaces {
                before: true,
                after: true,
            }),
        )
        .unwrap();
    context.draft_changed("node", "comment".into()).unwrap();
    let saved = context.before_controlled_rewrite(&prompt).unwrap().unwrap();
    assert!(saved.prompt.contains("comment=comment"));
    assert_eq!(drafts.view(&key()).prompt.as_ref(), prompt);
    context
        .open(
            "node".into(),
            3,
            None,
            Some(CitationInsertedSpaces {
                before: true,
                after: true,
            }),
        )
        .unwrap();
    let cancelled = context.cancel("node").unwrap().unwrap();
    assert_eq!(cancelled.prompt, "🦀");
    assert_eq!(cancelled.cursor, 2);
    drafts
        .set_prompt(&key(), source.clone(), source.encode_utf16().count())
        .unwrap();
    context.open("node".into(), 0, None, None).unwrap();
    context
        .draft_changed(
            "node",
            "😀".repeat(t3_contracts::assistant_citations::ASSISTANT_CITATION_MAX_COMMENT_LENGTH),
        )
        .unwrap();
    assert!(!context.dismiss("node", "outside-press").unwrap());
    drafts.set_prompt(&key(), "newer".into(), 5).unwrap();
    assert!(matches!(
        context.save("node", "saved"),
        Err(t3_client::ClientError::Cancelled)
    ));
    assert_eq!(&*drafts.view(&key()).prompt, "newer");
}

#[test]
fn new_thread_attachment_edits_fence_clearing_synchronously_and_survive_retarget() {
    use t3_client::thread_views::composer::{
        attachment_intake::IncomingFile, target::ComposerTarget,
    };
    let mut h = Harness::new("env");
    let runtime = t3_client::composition::ClientRuntime::new(
        h.platform.clone(),
        t3_client::ClientStore::default(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        h.spawner(),
    );
    h.settle();
    let drafts = runtime.composer_drafts();
    drafts.set_prompt_key("draft-id", "seed".into(), 4).unwrap();
    let captured = drafts.view_key("draft-id");
    let project = t3_contracts::environment::ScopedProjectRef {
        environment_id: EnvironmentId("env".into()),
        project_id: t3_client::types::ProjectId("p".into()),
    };
    drafts
        .update(|document| {
            t3_client::thread_views::composer::web_sessions::set_logical_project(
                document,
                "logical",
                &project,
                "draft-id",
                &json!({"cwd":"/workspace"}),
                "2026-01-01T00:00:00.000Z",
                &Default::default(),
            );
            Ok(())
        })
        .unwrap();
    assert!(drafts.view_key("draft-id").revision > captured.revision);
    assert!(
        !drafts
            .clear_key_revision("draft-id", captured.revision)
            .unwrap()
    );
    let captured = drafts.view_key("draft-id");
    let attachments = runtime
        .composer_attachments(&ComposerTarget::Draft {
            draft_id: "draft-id".into(),
            environment_id: Some(EnvironmentId("env".into())),
        })
        .unwrap();
    let intake = attachments.intake_bytes(vec![IncomingFile {
        name: "note.txt".into(),
        mime: "text/plain".into(),
        bytes: b"note".to_vec(),
        source: None,
        insertion: None,
    }]);
    assert!(matches!(intake.now_or_never(), Some(Ok(()))));
    assert!(drafts.view_key("draft-id").revision > captured.revision);
    assert!(
        !drafts
            .clear_key_revision("draft-id", captured.revision)
            .unwrap()
    );
    assert!(drafts.view_key("draft-id").prompt.starts_with("seed"));
    let id = attachments.items()[0].id.clone();
    drafts
        .update(|document| {
            let file = &mut document["draftsByThreadKey"]["draft-id"]["files"][0];
            file["uploadedAttachmentId"] = json!("uploaded");
            file["uploadEnvironmentId"] = json!("env");
            Ok(())
        })
        .unwrap();
    let replacement = runtime
        .composer_attachments(&ComposerTarget::Draft {
            draft_id: "draft-id".into(),
            environment_id: Some(EnvironmentId("other".into())),
        })
        .unwrap();
    assert_eq!(replacement.items().len(), 1);
    assert!(
        drafts.document().borrow()["draftsByThreadKey"]["draft-id"]["files"][0]
            .get("uploadedAttachmentId")
            .is_none()
    );
    attachments.remove(&id);
    assert_eq!(replacement.items().len(), 1);
    let revision = drafts.view_key("draft-id").revision;
    replacement.remove(&id);
    assert!(drafts.view_key("draft-id").revision > revision);
    assert!(!drafts.clear_key_revision("draft-id", revision).unwrap());
    let flush = drafts.clone();
    h.run(async move {
        flush.flush().await.unwrap();
    });
    let fresh = Rc::new(ComposerDraftService::new(Rc::new(h.platform.clone())));
    let load = fresh.clone();
    h.run(async move {
        load.load().await.unwrap();
    });
    assert!(fresh.view_key("draft-id").prompt.starts_with("seed"));
}

#[test]
fn questions_share_literal_drafts_keep_displaced_text_and_refuse_stale_or_denied_actions() {
    use t3_contracts::base_schemas::RuntimeRequestId;
    let mut h = Harness::new("env");
    h.server()
        .state
        .borrow_mut()
        .extra_methods
        .push(("assets.createUrl", t3_rpc::CallKind::Unary));
    let runtime = t3_client::composition::ClientRuntime::new(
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
    let key = ThreadKey {
        thread: ThreadId("t1".into()),
        ..key()
    };
    runtime.open_thread(&key);
    h.settle();
    let drafts = runtime.composer_drafts();
    drafts.set_prompt(&key, "normal draft".into(), 12).unwrap();
    let generation = runtime.store().snapshot().environments[&key.environment].session;
    runtime.store().update_thread(&key,generation,|thread|{
        let projection=Rc::make_mut(thread.projection.as_mut().unwrap());
        projection.runtime_requests.push(serde_json::from_value(json!({"id":"request","nodeId":"node","providerTurnId":null,"nativeRequestRef":null,"kind":"user_input","status":"pending","responseCapability":{"type":"live","providerSessionId":"session"},"createdAt":"2026-01-01T00:00:00.000Z","resolvedAt":null})).unwrap());
        projection.turn_items.push(serde_json::from_value(json!({"type":"user_input_request","id":"input-item","threadId":"t1","runId":null,"nodeId":"node","providerThreadId":null,"providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"ordinal":0,"status":"running","title":null,"startedAt":null,"completedAt":null,"updatedAt":"2026-01-01T00:00:00.000Z","requestId":"request","questions":[{"id":"scope","header":"Scope","question":"Which scope?","options":[{"label":"First","description":"First scope","value":"a"},{"label":"Second","description":"Second scope","value":"b"}],"initialAnswer":"seed"}]})).unwrap());true
    });
    let session = runtime.pending_user_input(&key);
    let view = session.view().unwrap();
    assert!(!view.disabled);
    assert_eq!(&*drafts.view(&key).prompt, "seed");
    assert_eq!(
        &*drafts.view_key(&drafts.thread_draft_key(&key)).prompt,
        "normal draft"
    );
    drafts.set_prompt(&key, "custom answer".into(), 13).unwrap();
    let request = RuntimeRequestId("request".into());
    session.toggle_option(&request, "scope", "a").unwrap();
    assert_eq!(session.view().unwrap().selected_option_values, vec!["a"]);
    assert_eq!(
        &*drafts.view_key(&drafts.thread_draft_key(&key)).prompt,
        "normal draft\n\ncustom answer"
    );
    drafts.set_prompt(&key, "custom answer".into(), 13).unwrap();
    assert!(session.view().unwrap().selected_option_values.is_empty());
    assert_eq!(
        &*drafts.view_key(&drafts.thread_draft_key(&key)).prompt,
        "normal draft"
    );
    session.toggle_option(&request, "scope", "a").unwrap();
    assert!(matches!(
        session.advance(&request, "stale-question"),
        Err(t3_client::ClientError::Cancelled)
    ));
    session.advance(&request, "scope").unwrap();
    assert!(session.view().unwrap().is_responding);
    h.settle();
    let failed = session.view().unwrap();
    assert!(!failed.is_responding);
    assert!(failed.error.is_some());
    assert_eq!(failed.selected_option_values, vec!["a"]);
    runtime.store().update_thread(&key,generation,|thread|{
        let projection=Rc::make_mut(thread.projection.as_mut().unwrap());
        if let t3_contracts::orchestration_v2::OrchestrationV2TurnItem::UserInputRequest(item)=projection.turn_items.last_mut().unwrap(){item.questions.push(serde_json::from_value(json!({"id":"next","header":"Next","question":"Next?","options":[],"initialAnswer":"/mo"})).unwrap());}true
    });
    drafts.set_prompt(&key, "/mo".into(), 3).unwrap();
    let suggestions = runtime.composer_suggestions(&key, None);
    let query = t3_client::thread_views::composer::suggestions::SuggestionRequest {
        trigger: t3_client::thread_views::composer::policy::detect_trigger("/mo", 3).unwrap(),
        generation: 1,
    };
    h.run(suggestions.query(Some(query.clone()))).unwrap();
    session.advance(&request, "scope").unwrap();
    assert_eq!(session.view().unwrap().question_index, 1);
    assert_eq!(&*drafts.view(&key).prompt, "/mo");
    assert!(matches!(
        suggestions.select(&query, "slash:model", "/mo", 3),
        Err(t3_client::ClientError::Cancelled)
    ));
    session.previous(&request, "next").unwrap();
    session.view();
    drafts
        .set_prompt(
            &key,
            "unsent [Linked](t3-context://v1/thread/thread_other)".into(),
            50,
        )
        .unwrap();
    let question_key = failed.question_draft_key.clone();
    let retired = runtime
        .composer_attachments(
            &t3_client::thread_views::composer::target::ComposerTarget::Draft {
                draft_id: question_key.clone(),
                environment_id: Some(key.environment.clone()),
            },
        )
        .unwrap();
    drafts.update(|document|{document["draftsByThreadKey"][&question_key]["threadContexts"]=json!([{"version":1,"kind":"thread","contextId":"thread_other","label":"Linked","title":"Linked","threadId":"other","environmentId":"env"}]);Ok(())}).unwrap();
    runtime.store().update_thread(&key, generation, |thread| {
        let projection = Rc::make_mut(thread.projection.as_mut().unwrap());
        projection.runtime_requests[0].status =
            t3_contracts::orchestration_v2::RuntimeRequestStatus::Expired;
        true
    });
    h.settle();
    assert!(
        drafts
            .view_key(&drafts.thread_draft_key(&key))
            .prompt
            .contains("unsent [Linked]")
    );
    assert!(matches!(
        retired
            .intake_bytes(vec![
                t3_client::thread_views::composer::attachment_intake::IncomingFile {
                    name: "late.txt".into(),
                    mime: "text/plain".into(),
                    bytes: b"late".to_vec(),
                    source: None,
                    insertion: None
                }
            ])
            .now_or_never(),
        Some(Err(t3_client::ClientError::Cancelled))
    ));
    assert!(session.view().is_none());
    let document = drafts.document();
    let document = document.borrow();
    assert_eq!(
        document["draftsByThreadKey"][drafts.thread_draft_key(&key)]["threadContexts"][0]["threadId"],
        "other"
    );
    assert!(drafts.view(&key).prompt.contains("unsent [Linked]"));
    drop(document);
    let normal = drafts
        .view_key(&drafts.thread_draft_key(&key))
        .prompt
        .clone();
    let answered_request = RuntimeRequestId("accepted-request".into());
    let mut config = runtime.store().snapshot().environments[&key.environment]
        .config
        .as_deref()
        .unwrap()
        .clone();
    config.environment.capabilities.question_attachments = Some(true);
    config.environment.capabilities.file_attachments = Some(
        t3_contracts::environment::ExecutionEnvironmentCapabilitiesFileAttachments {
            max_upload_bytes: 10_000,
        },
    );
    assert!(
        runtime
            .store()
            .set_config(&key.environment, generation, config)
    );
    runtime.store().update_thread(&key, generation, |thread| {
        let projection = Rc::make_mut(thread.projection.as_mut().unwrap());
        projection.runtime_requests[0].id =
            t3_contracts::orchestration_v2_id_table::IdOrIndex::Id(answered_request.clone());
        projection.runtime_requests[0].status =
            t3_contracts::orchestration_v2::RuntimeRequestStatus::Pending;
        if let t3_contracts::orchestration_v2::OrchestrationV2TurnItem::UserInputRequest(item) =
            projection.turn_items.last_mut().unwrap()
        {
            item.request_id =
                t3_contracts::orchestration_v2_id_table::IdOrIndex::Id(answered_request.clone());
            item.questions.truncate(1);
        }
        true
    });
    let accepted_key = session.view().unwrap().question_draft_key.clone();
    drafts.set_prompt(&key, "answered".into(), 8).unwrap();
    h.server()
        .state
        .borrow_mut()
        .rpc_script
        .entry("assets.createUrl".into())
        .or_default()
        .push_back(Ok(json!({"relativeUrl":"/asset/answer","expiresAt":10000})));
    drafts
        .update(|document| {
            document["draftsByThreadKey"][&accepted_key]["files"] = json!([{
                "type":"file", "id":"local-file", "name":"answer.txt",
                "mimeType":"text/plain", "sizeBytes":4, "file":null,
                "uploadedAttachmentId":"uploaded-answer", "uploadEnvironmentId":"env"
            }]);
            Ok(())
        })
        .unwrap();
    h.settle();
    assert!(!session.view().unwrap().response_disabled);
    h.server()
        .state
        .borrow_mut()
        .rpc_script
        .entry("orchestration.dispatchCommand".into())
        .or_default()
        .push_back(Ok(json!({"sequence":2})));
    session.advance(&answered_request, "scope").unwrap();
    assert!(session.advance(&answered_request, "scope").is_err());
    h.settle();
    assert!(session.view().unwrap().error.is_none());
    let call = h
        .server()
        .state
        .borrow()
        .rpc_calls
        .iter()
        .rev()
        .find(|(method, _)| method == "orchestration.dispatchCommand")
        .unwrap()
        .1
        .clone();
    assert_eq!(call["answers"]["scope"], "answered");
    assert_eq!(
        call["attachmentsByQuestionId"]["scope"][0]["id"],
        "uploaded-answer"
    );
    runtime.store().update_thread(&key, generation, |thread| {
        Rc::make_mut(thread.projection.as_mut().unwrap()).runtime_requests[0].status =
            t3_contracts::orchestration_v2::RuntimeRequestStatus::Resolved;
        true
    });
    h.settle();
    assert!(session.view().is_none());
    assert_eq!(
        drafts.view_key(&drafts.thread_draft_key(&key)).prompt,
        normal
    );
    assert!(drafts.view_key(&accepted_key).prompt.is_empty());
    h.server().state.borrow_mut().permissions = Some(vec!["orchestration:read".into()]);
    h.run(runtime.reconnect(&key.environment)).unwrap();
    h.settle();
    assert!(session.view().is_none_or(|view| view.disabled));
    assert!(session.toggle_option(&request, "scope", "b").is_err());
}

#[test]
fn stash_reloads_latest_entries_before_mutating_and_restores_the_shared_draft() {
    use t3_client::thread_views::composer::target::ComposerTarget;
    let mut h = Harness::new("env");
    let runtime = t3_client::composition::ClientRuntime::new(
        h.platform.clone(),
        t3_client::ClientStore::default(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        h.spawner(),
    );
    let stash = runtime.prompt_stash(ComposerTarget::Thread(key()));
    h.settle();
    let drafts = runtime.composer_drafts();
    drafts
        .set_prompt(&key(), " saved prompt ".into(), 14)
        .unwrap();
    assert!(stash.snapshot().can_stash);
    h.run(stash.stash_current()).unwrap();
    assert_eq!(&*drafts.view(&key()).prompt, "");
    let entries = stash.snapshot().entries;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].prompt, "saved prompt");
    drafts.set_prompt(&key(), "newer".into(), 5).unwrap();
    h.run(stash.restore(entries[0].id.clone()).unwrap())
        .unwrap();
    assert_eq!(&*drafts.view(&key()).prompt, "newer\n\nsaved prompt");
    assert!(stash.snapshot().entries.is_empty());
    assert!(stash.restore(entries[0].id.clone()).is_err());
    drafts
        .set_prompt_key("new-task-1", "draft id".into(), 8)
        .unwrap();
    let raw = drafts.view_key("new-task-1");
    assert_eq!(&*raw.prompt, "draft id");
    assert!(Rc::ptr_eq(&raw, &drafts.view_key("new-task-1")));
    assert!(
        drafts
            .clear_key_revision("new-task-1", raw.revision)
            .unwrap()
    );
}

#[test]
fn attachment_session_updates_the_same_persisted_document_and_send_blocker() {
    use t3_client::thread_views::composer::{
        attachment_intake::IncomingFile, target::ComposerTarget,
    };
    let mut h = Harness::new("env");
    let runtime = t3_client::composition::ClientRuntime::new(
        h.platform.clone(),
        t3_client::ClientStore::default(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        h.spawner(),
    );
    h.settle();
    let attachments = runtime
        .composer_attachments(&ComposerTarget::Thread(key()))
        .unwrap();
    h.settle();
    let intake = attachments.clone();
    h.run(async move {
        intake
            .intake_bytes(vec![IncomingFile {
                name: "note.txt".into(),
                mime: "text/plain".into(),
                bytes: b"text".to_vec(),
                source: None,
                insertion: None,
            }])
            .await
    })
    .unwrap();
    h.settle();
    assert_eq!(attachments.items().len(), 1);
    assert!(
        attachments
            .block_reason()
            .unwrap()
            .contains("Waiting for the server")
    );
    let drafts = runtime.composer_drafts();
    let revision = drafts.view(&key()).revision;
    assert!(revision > 0);
    let drafts_to_flush = drafts.clone();
    h.run(async move {
        drafts_to_flush.flush().await.unwrap();
    });
    let fresh = Rc::new(ComposerDraftService::new(Rc::new(h.platform.clone())));
    let load = fresh.clone();
    h.run(async move {
        load.load().await.unwrap();
    });
    assert_eq!(
        fresh.document().borrow()["draftsByThreadKey"]["env:thread"]["files"][0]["name"],
        "note.txt"
    );
    attachments.remove(&attachments.items()[0].id);
    h.settle();
    assert!(drafts.view(&key()).revision > revision);
}

#[test]
fn composer_banners_bypass_grace_for_approval_preserve_code_and_reject_stale_actions() {
    use t3_client::{
        connection::{ConnectionFailure, FailureKind, Phase},
        thread_views::composer::target::ComposerTarget,
    };
    let mut h = Harness::new("env");
    let runtime = t3_client::composition::ClientRuntime::new(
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
    h.settle();
    let id = EnvironmentId("env".into());
    let banners = runtime.composer_banners(ComposerTarget::Thread(key()));
    assert!(banners.snapshot().is_empty());
    let mut state = runtime.client(&id).unwrap().state();
    state.phase = Phase::Backoff;
    runtime.store().set_connection(id.clone(), state.clone());
    assert!(banners.snapshot().is_empty());
    state.last_failure = Some(ConnectionFailure::new(
        FailureKind::ApprovalPending,
        "Approve this device with code ABC-123",
    ));
    runtime.store().set_connection(id.clone(), state.clone());
    let view = banners.snapshot();
    assert_eq!(view.len(), 1);
    assert!(view[0].title.ends_with("is waiting to approve this device"));
    assert_eq!(
        view[0].description.as_deref(),
        Some("Approve this device with code ABC-123")
    );
    assert_eq!(view[0].actions[0].label, "Retry now");
    assert!(Rc::ptr_eq(&view[0], &banners.snapshot()[0]));
    state.phase = Phase::Connected;
    state.last_failure = None;
    runtime.store().set_connection(id.clone(), state);
    assert!(matches!(
        h.run(banners.invoke(&view[0].id, "reconnect")),
        Err(t3_client::ClientError::Cancelled)
    ));
    use t3_client::services::updates::{ServerUpdateStage, ServerUpdateState};
    let updates = runtime.composer_server_updates().state(id);
    let failure = ServerUpdateState::Failed {
        stage: ServerUpdateStage::Downloading,
        from_version: runtime.store().snapshot().environments[&key().environment]
            .config
            .as_ref()
            .unwrap()
            .environment
            .server_version
            .0
            .clone(),
        target_version: "0.0.2".into(),
        message: "download refused".into(),
    };
    assert!(updates.finish(updates.begin(), failure.clone(), 0, true));
    let failed = banners.snapshot();
    assert_eq!(failed.len(), 1);
    h.run(banners.invoke(&failed[0].id, "dismiss")).unwrap();
    assert!(banners.snapshot().is_empty());
    let remounted = runtime.composer_banners(ComposerTarget::Thread(key()));
    assert!(remounted.snapshot().is_empty());
    assert!(updates.finish(updates.begin(), ServerUpdateState::Idle, 0, true));
    assert!(updates.finish(updates.begin(), failure, 0, true));
    assert_eq!(banners.snapshot().len(), 1);
    assert_eq!(remounted.snapshot().len(), 1);
}

#[test]
fn web_draft_hydration_cursor_and_captured_revision_preserve_new_edits() {
    let mut h = Harness::new("env");
    let drafts = Rc::new(ComposerDraftService::new(Rc::new(h.platform.clone())));
    let load = drafts.clone();
    h.run(async move {
        load.load().await.unwrap();
    });
    drafts.set_prompt(&key(), "first 🦀".into(), 8).unwrap();
    let captured = drafts.view(&key());
    assert_eq!(captured.cursor, 8);
    assert!(Rc::ptr_eq(&captured, &drafts.view(&key())));
    drafts
        .set_prompt(&key(), "typed meanwhile".into(), 99)
        .unwrap();
    assert!(!drafts.clear_revision(&key(), captured.revision).unwrap());
    assert_eq!(&*drafts.view(&key()).prompt, "typed meanwhile");
    let save = drafts.clone();
    h.run(async move {
        save.flush().await.unwrap();
    });
    let fresh = Rc::new(ComposerDraftService::new(Rc::new(h.platform.clone())));
    let load = fresh.clone();
    h.run(async move {
        load.load().await.unwrap();
    });
    assert_eq!(&*fresh.view(&key()).prompt, "typed meanwhile");
    assert_eq!(fresh.view(&key()).cursor, 15);
    assert!(
        fresh
            .clear_revision(&key(), fresh.view(&key()).revision)
            .unwrap()
    );
}

#[test]
fn unreadable_web_document_is_retained_and_other_writers_are_merged() {
    let mut h = Harness::new("env");
    let platform = h.platform.clone();
    h.run(async move {
        platform
            .write(
                StorageArea::Ordinary,
                vec![StorageWrite {
                    key: storage_key(DraftFormat::Web),
                    value: Some(b"broken".to_vec()),
                }],
            )
            .await
            .unwrap();
    });
    let drafts = Rc::new(ComposerDraftService::new(Rc::new(h.platform.clone())));
    let load = drafts.clone();
    assert!(h.run(async move { load.load().await }).is_err());
    assert!(!drafts.view(&key()).writable);
    assert!(
        drafts
            .set_prompt_key("new-thread-draft", "overwrite".into(), 9)
            .is_err()
    );
    assert!(
        drafts
            .update(|document| {
                document["draftsByThreadKey"]["new-thread-draft"] = json!({"prompt":"overwrite"});
                Ok(())
            })
            .is_err()
    );
    assert!(drafts.view_key("new-thread-draft").prompt.is_empty());
    let platform = h.platform.clone();
    assert_eq!(
        h.run(async move {
            platform
                .get(StorageArea::Ordinary, storage_key(DraftFormat::Web))
                .await
                .unwrap()
        }),
        Some(b"broken".to_vec())
    );
    let platform = h.platform.clone();
    h.run(async move { platform.write(StorageArea::Ordinary, vec![StorageWrite { key: storage_key(DraftFormat::Web), value: Some(serde_json::to_vec(&json!({"version":9,"state":{"draftsByThreadKey":{},"draftThreadsByThreadKey":{},"logicalProjectDraftThreadKeyByLogicalProjectKey":{},"future":{"keep":true}}})).unwrap()) }]).await.unwrap(); });
    let load = drafts.clone();
    h.run(async move {
        load.load().await.unwrap();
    });
    let other = Rc::new(ComposerDraftService::new(Rc::new(h.platform.clone())));
    let load = other.clone();
    h.run(async move {
        load.load().await.unwrap();
    });
    let mut changes = drafts.changes();
    assert!(changes.next().now_or_never().unwrap().is_some());
    drafts.set_prompt(&key(), "local".into(), 5).unwrap();
    assert!(changes.next().now_or_never().unwrap().is_some());
    let second = ThreadKey {
        thread: ThreadId("other".into()),
        ..key()
    };
    other.set_prompt(&second, "remote".into(), 6).unwrap();
    h.run(async move {
        other.flush().await.unwrap();
    });
    let save = drafts.clone();
    h.run(async move {
        save.flush().await.unwrap();
    });
    let platform = h.platform.clone();
    let bytes = h.run(async move {
        platform
            .get(StorageArea::Ordinary, storage_key(DraftFormat::Web))
            .await
            .unwrap()
            .unwrap()
    });
    let saved = SavedDraftDocument::decode_web(&bytes).unwrap();
    assert_eq!(
        saved.state()["draftsByThreadKey"]["env:thread"]["prompt"],
        "local"
    );
    assert_eq!(
        saved.state()["draftsByThreadKey"]["env:other"]["prompt"],
        "remote"
    );
    assert_eq!(saved.state()["future"]["keep"], true);
}

#[test]
fn prepared_checkout_links_once_after_acceptance_and_link_refusal_keeps_the_launch() {
    use t3_client::thread_views::composer::{
        delivery_policy::ThreadSettings,
        send::{SendOptions, SendState},
    };
    for link_succeeds in [true, false] {
        let mut h = Harness::new("env");
        h.server()
            .state
            .borrow_mut()
            .extra_methods
            .push(("orchestration.launchThread", t3_rpc::CallKind::Unary));
        let runtime = t3_client::composition::ClientRuntime::new(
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
        h.settle();
        let target = ThreadKey {
            thread: ThreadId("prepared".into()),
            ..key()
        };
        let generation = runtime.store().snapshot().environments[&target.environment].session;
        let send = runtime.messages(&target.environment).unwrap();
        let mut config: t3_contracts::server::ServerConfig =
            serde_json::from_value(fake_server::config("env")).unwrap();
        config.managed_policy = None;
        config.settings = Default::default();
        config.providers.0 =
            vec![serde_json::from_value(json!({
            "instanceId":"codex", "driver":"codex", "enabled":true, "installed":true,
            "version":null, "status":"ready", "auth":{"status":"authenticated"},
            "checkedAt":"2026-01-01T00:00:00.000Z",
            "models":[{"slug":"gpt-5.4", "name":"GPT", "isCustom":false, "capabilities":null}],
            "slashCommands":[], "skills":[]
        })).unwrap()];
        send.connect(
            generation,
            Rc::new(
                runtime
                    .client(&target.environment)
                    .unwrap()
                    .session()
                    .unwrap(),
            ),
            Rc::new(config),
        )
        .unwrap();
        let url = "https://github.com/Acme/Repo/pull/123";
        let mut projection = fake_server::thread_snapshot("t1")["projection"].clone();
        projection["thread"]["id"] = json!(target.thread);
        let (accept_launch, acceptance) = futures::channel::oneshot::channel::<()>();
        let acceptance = Rc::new(std::cell::RefCell::new(Some(acceptance)));
        let launches = Rc::new(std::cell::RefCell::new(Vec::new()));
        let observed_launches = launches.clone();
        let reply = json!({"threadId":target.thread, "projection":projection, "resumed":false, "sequence":20});
        h.server().state.borrow_mut().extra_rpc = Some(Rc::new(move |request| {
            if request.tag != "orchestration.launchThread" {
                return None;
            }
            observed_launches.borrow_mut().push(request.payload.clone());
            let accepted = acceptance.borrow_mut().take().unwrap();
            let reply = reply.clone();
            Some(t3_rpc::HandlerOutput::Unary(
                async move {
                    accepted.await.unwrap();
                    t3_rpc::Exit::success(reply)
                }
                .boxed_local(),
            ))
        }));
        {
            let mut server = h.server().state.borrow_mut();
            server.rpc_script.entry("orchestration.dispatchCommand".into()).or_default().push_back(
                if link_succeeds { Ok(json!({"sequence":21})) } else {
                    Err(json!({"_tag":"OrchestrationV2DispatchCommandError", "commandId":"link", "commandType":"thread.pull-request.link", "message":"Link refused", "detail":"forge is offline"}))
                },
            );
        }
        let creation: t3_client::thread_views::outbox::QueuedCreation =
            serde_json::from_value(json!({
                "projectId":"project", "projectCwd":"/workspace", "workspaceMode":"local",
                "branch":"pr-123", "worktreePath":"/prepared", "checkoutPullRequestUrl":url
            }))
            .unwrap();
        let saved = serde_json::to_value(&creation).unwrap();
        assert_eq!(saved["checkoutPullRequestUrl"], url);
        assert!(saved.get("pullRequestReference").is_none());
        assert_eq!(
            serde_json::from_value::<t3_client::thread_views::outbox::QueuedCreation>(saved)
                .unwrap(),
            creation
        );
        let drafts = runtime.composer_drafts();
        drafts
            .set_prompt(&target, "first message".into(), 13)
            .unwrap();
        let queued = send.clone();
        let destination = target.clone();
        let id = h
            .run(async move {
                queued
                    .submit(
                        &destination,
                        "first message".into(),
                        SendOptions {
                            creation: Some(creation),
                            settings: Some(ThreadSettings {
                                model_selection: serde_json::from_value(
                                    json!({"instanceId":"codex", "model":"gpt-5.4"}),
                                )
                                .unwrap(),
                                runtime_mode:
                                    t3_contracts::provider_policy::RuntimeMode::FullAccess,
                                interaction_mode:
                                    t3_contracts::provider_policy::ProviderInteractionMode::Default,
                            }),
                            ..Default::default()
                        },
                    )
                    .await
            })
            .unwrap();
        h.settle();
        assert_eq!(send.state(&id), Some(SendState::Dispatching));
        assert!(
            !h.server()
                .state
                .borrow()
                .rpc_calls
                .iter()
                .any(|(method, input)| {
                    method == "orchestration.dispatchCommand"
                        && input["type"] == "thread.pull-request.link"
                })
        );
        accept_launch.send(()).unwrap();
        h.settle();
        assert_eq!(
            send.state(&id),
            Some(SendState::Accepted { sequence: Some(20) })
        );
        assert!(drafts.view(&target).prompt.is_empty());
        assert!(send.delivery_problem().is_none());
        let calls = h.server().state.borrow().rpc_calls.clone();
        let links = calls
            .iter()
            .enumerate()
            .filter(|(_, (method, input))| {
                method == "orchestration.dispatchCommand"
                    && input["type"] == "thread.pull-request.link"
            })
            .collect::<Vec<_>>();
        assert_eq!(launches.borrow().len(), 1);
        assert_eq!(links.len(), 1);
        assert_eq!(
            launches.borrow()[0]["workspaceStrategy"]["type"],
            "existing_worktree"
        );
        assert_eq!(links[0].1.1["host"], "github.com");
        assert_eq!(links[0].1.1["repository"], "acme/repo");
        assert_eq!(links[0].1.1["number"], 123);
        assert_eq!(links[0].1.1["url"], url);
        assert_eq!(links[0].1.1["source"], "manual");
        assert!(
            !calls
                .iter()
                .any(|(method, _)| method == "git.preparePullRequestThread")
        );
        assert_eq!(
            send.checkout_pull_request_link_error(&id).is_none(),
            link_succeeds
        );
        if !link_succeeds {
            assert!(
                send.checkout_pull_request_link_error(&id)
                    .unwrap()
                    .to_string()
                    .contains("forge is offline")
            );
        }
        let stepped = send.clone();
        assert!(
            h.run(async move { stepped.step().await })
                .unwrap()
                .is_none()
        );
        h.settle();
        assert_eq!(
            h.server()
                .state
                .borrow()
                .rpc_calls
                .iter()
                .filter(|(method, input)| method == "orchestration.dispatchCommand"
                    && input["type"] == "thread.pull-request.link")
                .count(),
            1
        );
    }
}

#[test]
fn accepted_send_clears_its_snapshot_and_recovers_beside_a_newer_edit() {
    use t3_client::{ClientStore, composition::ClientRuntime, connection::PairingInput};
    use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;
    let mut h = Harness::new("env");
    let runtime = ClientRuntime::new(
        h.platform.clone(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        h.spawner(),
    );
    h.run(runtime.pair(PairingInput {
        pairing_url: Some(format!("{}/pair#token=pairing-token", fake_server::ORIGIN)),
        ..Default::default()
    }))
    .unwrap();
    h.settle();
    let target = ThreadKey {
        thread: ThreadId("t1".into()),
        ..key()
    };
    runtime.open_thread(&target);
    h.settle();
    let drafts = runtime.composer_drafts();
    drafts
        .set_prompt(&target, "refused prompt".into(), 14)
        .unwrap();
    h.server().state.borrow_mut().hold_dispatches = true;
    h.run(runtime.send_message(&target, "refused prompt".into()))
        .unwrap();
    assert!(drafts.view(&target).prompt.is_empty());
    drafts
        .set_prompt(&target, "typed meanwhile".into(), 15)
        .unwrap();
    h.server().hang_up();
    h.settle();
    assert_eq!(&*drafts.view(&target).prompt, "typed meanwhile");
    let message = runtime.pending_messages(&target)[0].message.clone();
    let recovery = drafts.clone();
    h.run(async move {
        recovery.recover_message(&message).await.unwrap();
    });
    assert_eq!(
        &*drafts.view(&target).prompt,
        "typed meanwhile\n\nrefused prompt"
    );
    let message = runtime.pending_messages(&target)[0].message.clone();
    let recovery = drafts.clone();
    h.run(async move {
        recovery.recover_message(&message).await.unwrap();
    });
    assert_eq!(
        &*drafts.view(&target).prompt,
        "typed meanwhile\n\nrefused prompt"
    );
    drop(runtime);
    h.settle();
}

#[test]
fn prepared_checkout_url_survives_outbox_encoding_and_durable_refusal_recovery() {
    use t3_client::thread_views::outbox::{QueuedMessage, decode_message, encode_message};
    let mut h = Harness::new("env");
    let url = "https://github.com/acme/repo/pull/123";
    let message: QueuedMessage = serde_json::from_value(json!({
        "environmentId":"env", "threadId":"prepared", "messageId":"first-message",
        "commandId":"launch", "text":"first prompt", "attachments":[],
        "createdAt":"2026-01-01T00:00:00.000Z",
        "creation":{"projectId":"project", "workspaceMode":"local", "branch":"pr-123",
            "worktreePath":"/prepared", "checkoutPullRequestUrl":url}
    }))
    .unwrap();
    let encoded = encode_message(&message).unwrap();
    let decoded = decode_message(encoded.clone()).unwrap();
    assert_eq!(
        decoded
            .creation
            .as_ref()
            .unwrap()
            .checkout_pull_request_url
            .as_deref(),
        Some(url)
    );
    let mut legacy = encoded;
    legacy["creation"]
        .as_object_mut()
        .unwrap()
        .remove("checkoutPullRequestUrl");
    assert!(
        decode_message(legacy)
            .unwrap()
            .creation
            .unwrap()
            .checkout_pull_request_url
            .is_none()
    );
    let drafts = Rc::new(ComposerDraftService::new(Rc::new(h.platform.clone())));
    let recovery = drafts.clone();
    let key = h
        .run(async move { recovery.recover_message(&decoded).await })
        .unwrap();
    let fresh = Rc::new(ComposerDraftService::new(Rc::new(h.platform.clone())));
    let load = fresh.clone();
    h.run(async move { load.load().await }).unwrap();
    let creation = fresh.document().borrow()["draftsByThreadKey"][&key]["queuedCreation"].clone();
    assert_eq!(creation["checkoutPullRequestUrl"], url);
    assert_eq!(creation["worktreePath"], "/prepared");
    assert_eq!(&*fresh.view_key(&key).prompt, "first prompt");
}

#[test]
fn persisted_file_verification_marks_expiry_and_retains_ids_after_transient_failure() {
    use t3_client::thread_views::composer::{
        attachment_intake::UploadState, target::ComposerTarget,
    };
    for missing in [true, false] {
        let mut h = Harness::new("env");
        h.server()
            .state
            .borrow_mut()
            .extra_methods
            .push(("assets.createUrl", t3_rpc::CallKind::Unary));
        let runtime = t3_client::composition::ClientRuntime::new(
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
        h.settle();
        let id = EnvironmentId("env".into());
        let snapshot = runtime.store().snapshot();
        let generation = snapshot.environments[&id].session;
        let mut config = snapshot.environments[&id]
            .config
            .as_deref()
            .unwrap()
            .clone();
        config.environment.capabilities.file_attachments = None;
        runtime.store().set_config(&id, generation, config.clone());
        let image_only = runtime
            .composer_attachments(&ComposerTarget::Draft {
                draft_id: "image-only-server".into(),
                environment_id: Some(id.clone()),
            })
            .unwrap();
        h.settle();
        assert!(image_only.capabilities().known);
        assert!(image_only.capabilities().uploads);
        config.environment.capabilities.file_attachments = Some(
            t3_contracts::environment::ExecutionEnvironmentCapabilitiesFileAttachments {
                max_upload_bytes: 10_000,
            },
        );
        runtime.store().set_config(&id, generation, config);
        let resource = t3_contracts::assets::AssetResource::Attachment {
            attachment_id: t3_contracts::base_schemas::TrimmedNonEmptyString("uploaded".into()),
            file_name: None,
            mime_type: None,
            disposition: None,
            render_intent: None,
        };
        h.server().state.borrow_mut().rpc_script.entry("assets.createUrl".into()).or_default()
            .push_back(Err(if missing {
                json!({"_tag":"AssetAttachmentNotFoundError", "resource":resource})
            } else {
                json!({"_tag":"AssetWorkspaceResolutionError", "resource":resource, "cause":{"message":"offline"}})
            }));
        let target = ComposerTarget::Draft {
            draft_id: "persisted-file".into(),
            environment_id: Some(id),
        };
        let session = runtime.composer_attachments(&target).unwrap();
        let drafts = runtime.composer_drafts();
        drafts.update(|document| {
            document["draftsByThreadKey"]["persisted-file"] = json!({"prompt":"", "files":[{
                "type":"file", "id":"file", "name":"answer.txt", "mimeType":"text/plain", "sizeBytes":4,
                "file":null, "uploadedAttachmentId":"uploaded", "uploadEnvironmentId":"env"
            }]});
            Ok(())
        }).unwrap();
        h.settle();
        let item = session.items().remove(0);
        let file =
            drafts.document().borrow()["draftsByThreadKey"]["persisted-file"]["files"][0].clone();
        if missing {
            assert!(item.needs_reattach);
            assert_eq!(item.upload, UploadState::Idle);
            assert!(file.get("uploadedAttachmentId").is_none());
        } else {
            assert!(!item.needs_reattach);
            assert!(
                matches!(item.upload, UploadState::Failed(ref reason) if reason == "Uploaded file could not be verified. Retry when the server reconnects.")
            );
            assert_eq!(file["uploadedAttachmentId"], "uploaded");
        }
        let calls = &h.server().state.borrow().rpc_calls;
        assert_eq!(
            calls
                .iter()
                .filter(|(method, _)| method == "assets.createUrl")
                .count(),
            1
        );
        assert!(!calls.iter().any(|(method, _)| matches!(
            method.as_str(),
            "attachments.createUploadUrl" | "attachments.delete"
        )));
    }
}

#[test]
fn draft_subscription_delivers_an_edit_then_ends_with_its_authority() {
    let mut h = Harness::new("env");
    let drafts = Rc::new(ComposerDraftService::new(Rc::new(h.platform.clone())));
    let load = drafts.clone();
    h.run(async move {
        load.load().await.unwrap();
    });
    let mut changes = drafts.changes();
    assert_eq!(changes.next().now_or_never(), Some(Some(())));
    drafts.set_prompt(&key(), "edit".into(), 4).unwrap();
    assert_eq!(changes.next().now_or_never(), Some(Some(())));
    drop(drafts);
    assert_eq!(changes.next().now_or_never(), Some(None));
}

#[test]
fn web_draft_round_trip_retains_image_bytes_contexts_model_intent_and_unknown_fields() {
    let mut h = Harness::new("env");
    let drafts = Rc::new(ComposerDraftService::new(Rc::new(h.platform.clone())));
    let load = drafts.clone();
    h.run(async move {
        load.load().await.unwrap();
    });
    drafts.update(|document| {
        document["draftsByThreadKey"]["env:thread"] = json!({"prompt":"explain", "images":[{"id":"image","type":"image","name":"pixel.png","mimeType":"image/png","sizeBytes":3,"dataUrl":"data:image/png;base64,AQID","previewUrl":"data:image/png;base64,AQID"}], "files":[], "terminalContexts":[],"reviewComments":[],"previewAnnotations":[], "threadContexts":[],"environmentContexts":[], "modelSelectionByProvider":{"codex":{"instanceId":"codex","model":"saved","options":[{"id":"effort","value":"high"}]}},"activeProvider":"codex","future":{"keep":true}});
        Ok(())
    }).unwrap();
    let save = drafts.clone();
    h.run(async move {
        save.flush().await.unwrap();
    });
    let fresh = Rc::new(ComposerDraftService::new(Rc::new(h.platform.clone())));
    let load = fresh.clone();
    h.run(async move {
        load.load().await.unwrap();
    });
    let document = fresh.document();
    let document = document.borrow();
    let draft = &document["draftsByThreadKey"]["env:thread"];
    assert_eq!(draft["images"][0]["dataUrl"], "data:image/png;base64,AQID");
    assert_eq!(
        draft["modelSelectionByProvider"]["codex"]["options"][0]["value"],
        "high"
    );
    assert_eq!(draft["future"]["keep"], true);
}

#[test]
fn voice_without_pcm_capture_is_unavailable_without_requesting_microphone_permission() {
    use futures::StreamExt;
    use t3_client::thread_views::composer::voice_service::{
        ComposerVoiceSession, VOICE_UNAVAILABLE_REASON,
    };
    let mut h = Harness::new("env");
    let voice = ComposerVoiceSession::default();
    let first = voice.snapshot();
    assert!(!first.available);
    assert_eq!(first.unavailable_reason, Some(VOICE_UNAVAILABLE_REASON));
    assert!(Rc::ptr_eq(&first, &voice.snapshot()));
    h.run(async move {
        let mut changes = voice.changes();
        assert!(changes.next().await.is_some());
        assert!(changes.next().await.is_none());
        assert!(matches!(
            voice.start().await,
            Err(t3_client::ClientError::Unsupported(
                VOICE_UNAVAILABLE_REASON
            ))
        ));
    });
}

#[test]
fn primary_actions_and_interrupt_recheck_destination_permission_and_preserve_rejection_detail() {
    use t3_client::{
        ClientError, ClientStore, composition::ClientRuntime, connection::PairingInput,
    };
    use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;
    let mut h = Harness::new("env");
    let runtime = ClientRuntime::new(
        h.platform.clone(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        h.spawner(),
    );
    let target = ThreadKey {
        thread: ThreadId("t1".into()),
        ..key()
    };
    let actions = runtime.composer_primary_actions(&target);
    assert!(actions.snapshot().is_environment_unavailable);
    assert!(!actions.snapshot().can_operate_thread);
    h.run(runtime.pair(PairingInput {
        pairing_url: Some(format!("{}/pair#token=pairing-token", fake_server::ORIGIN)),
        ..Default::default()
    }))
    .unwrap();
    runtime.open_thread(&target);
    h.settle();
    let drafts = runtime.composer_drafts();
    drafts.set_prompt(&target, "hello".into(), 5).unwrap();
    assert!(actions.snapshot().has_sendable_content);
    assert!(actions.snapshot().can_operate_thread);
    let endpoint = runtime
        .client(&target.environment)
        .unwrap()
        .session()
        .unwrap();
    let platform = h.platform.clone();
    let store = runtime.store().clone();
    let key = target.clone();
    let session = endpoint.clone();
    let error = h
        .run(async move {
            t3_client::thread_views::composer::interrupt::interrupt_thread(
                &platform, &store, session, &key, true,
            )
            .await
        })
        .unwrap_err();
    assert!(matches!(error, ClientError::Rejected { .. }));
    assert!(
        error
            .to_string()
            .contains("No orchestration provider adapter is registered for codex.")
    );
    let generation = runtime.store().snapshot().environments[&target.environment].session;
    runtime
        .store()
        .update_thread(&target, generation, |thread| {
            let projection = Rc::make_mut(thread.projection.as_mut().unwrap());
            projection.runs.push(serde_json::from_value(json!({
            "id":"compact-run", "threadId":"t1", "ordinal":1,
            "providerInstanceId":"codex", "modelSelection":{"instanceId":"codex","model":"gpt-5.4"},
            "providerThreadId":null, "userMessageId":"compact-message", "rootNodeId":null,
            "activeAttemptId":null, "status":"running", "requestedAt":fake_server::NOW,
            "startedAt":fake_server::NOW, "completedAt":null, "checkpointId":null,
            "contextHandoffId":null
        })).unwrap());
            let mut item = serde_json::to_value(&projection.visible_turn_items[0].item).unwrap();
            item.as_object_mut().unwrap().extend(
                json!({
                    "type":"user_message", "runId":"compact-run", "messageId":"compact-message",
                    "text":"  /COMPACT  ", "attachments":[], "inputIntent":"turn_start",
                    "createdBy":"user", "creationSource":"web"
                })
                .as_object()
                .unwrap()
                .clone(),
            );
            projection.visible_turn_items[0].item = serde_json::from_value(item).unwrap();
            true
        });
    assert!(!actions.snapshot().can_steer);
    drafts
        .set_prompt(&target, "a different follow-up".into(), 21)
        .unwrap();
    assert!(!actions.snapshot().can_steer);
    runtime
        .store()
        .update_thread(&target, generation, |thread| {
            let projection = Rc::make_mut(thread.projection.as_mut().unwrap());
            if let t3_contracts::orchestration_v2::OrchestrationV2TurnItem::UserMessage(message) =
                &mut projection.visible_turn_items[0].item
            {
                message.text = "ordinary work".into();
            }
            true
        });
    assert!(actions.snapshot().can_steer);
    h.server().state.borrow_mut().permissions = Some(vec!["orchestration:read".into()]);
    h.run(runtime.reconnect(&target.environment)).unwrap();
    h.settle();
    assert!(!actions.snapshot().can_operate_thread);
    assert_eq!(
        actions.snapshot().send_disabled_reason.as_deref(),
        Some("This connection cannot change threads.")
    );
    assert!(matches!(
        h.run(runtime.interrupt_thread(&target)),
        Err(ClientError::PermissionDenied { .. })
    ));
}

const STASH_IMAGE_NAMESPACE: &str = "prompt-stash-images";
const STASH_GIF: &str =
    "data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAICRAEAOw==";

fn stash_runtime(h: &Harness) -> t3_client::composition::ClientRuntime<fake_server::TestPlatform> {
    t3_client::composition::ClientRuntime::new(
        h.platform.clone(),
        t3_client::ClientStore::default(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        h.spawner(),
    )
}

fn draft_image(id: &str, name: &str, data: String) -> serde_json::Value {
    let payload = data.split_once(',').unwrap().1;
    let size = payload.len() / 4 * 3 - (payload.len() - payload.trim_end_matches('=').len());
    json!({"type":"image","id":id,"name":name,"mimeType":"image/gif","sizeBytes":size,
        "file":"memory","dataUrl":data,"previewUrl":data})
}

#[test]
fn image_only_stash_survives_client_reload_and_restore_detaches_its_storage() {
    use t3_client::thread_views::composer::{target::ComposerTarget, web_content};
    let mut h = Harness::new("env");
    let runtime = stash_runtime(&h);
    let stash = runtime.prompt_stash(ComposerTarget::Thread(key()));
    h.settle();
    let drafts = runtime.composer_drafts();
    let image = draft_image("../../image-id", "../picture.gif", STASH_GIF.into());
    drafts
        .update(|document| {
            web_content::add_images(document, "env:thread", std::slice::from_ref(&image), false);
            Ok(())
        })
        .unwrap();
    h.run(stash.stash_current()).unwrap();
    let entry = stash.snapshot().entries[0].clone();
    assert!(entry.prompt.is_empty());
    assert_eq!(entry.attachments.len(), 1);
    assert_eq!(entry.attachments[0].name, "../picture.gif");
    assert!(entry.attachments[0].data_url.is_empty());
    assert_eq!(
        drafts.document().borrow()["draftsByThreadKey"]["env:thread"]["images"]
            .as_array()
            .map_or(0, Vec::len),
        0
    );

    let restarted = stash_runtime(&h);
    let stash = restarted.prompt_stash(ComposerTarget::Thread(key()));
    h.settle();
    h.run(stash.restore(entry.id.clone()).unwrap()).unwrap();
    assert!(stash.snapshot().entries.is_empty());
    let drafts = restarted.composer_drafts();
    let document = drafts.document();
    let image = &document.borrow()["draftsByThreadKey"]["env:thread"]["images"][0];
    assert_eq!(image["previewUrl"], STASH_GIF);
    assert_eq!(image["dataUrl"], STASH_GIF);
    assert!(
        futures::executor::block_on(
            h.platform
                .list(StorageArea::Ordinary, STASH_IMAGE_NAMESPACE.into())
        )
        .unwrap()
        .is_empty()
    );
}

#[test]
fn deleting_or_evicting_a_stash_removes_only_its_images() {
    use t3_client::thread_views::composer::{target::ComposerTarget, web_content};
    use t3_client::view_logic::shell::stash::MAX_ENTRIES;
    let mut h = Harness::new("env");
    let runtime = stash_runtime(&h);
    let stash = runtime.prompt_stash(ComposerTarget::Thread(key()));
    h.settle();
    let drafts = runtime.composer_drafts();
    let platform = h.platform.clone();
    let image = draft_image("shared-id", "same.gif", STASH_GIF.into());
    for prompt in ["Oldest", "Next"] {
        t3_client::platform::Platform::random_bytes(&h.platform, 1).unwrap();
        drafts.set_prompt(&key(), prompt.into(), 0).unwrap();
        drafts
            .update(|document| {
                web_content::add_images(
                    document,
                    "env:thread",
                    std::slice::from_ref(&image),
                    false,
                );
                Ok(())
            })
            .unwrap();
        h.run(stash.stash_current()).unwrap();
    }
    let next = stash.snapshot().entries[0].id.clone();
    let keys = || platform.list(StorageArea::Ordinary, STASH_IMAGE_NAMESPACE.into());
    assert_eq!(futures::executor::block_on(keys()).unwrap().len(), 2);
    for n in 0..MAX_ENTRIES - 1 {
        // The fake emits a repeating 256-byte sequence; vary the UUID start byte.
        t3_client::platform::Platform::random_bytes(&h.platform, 1).unwrap();
        drafts.set_prompt(&key(), format!("Prompt {n}"), 0).unwrap();
        h.run(stash.stash_current()).unwrap();
    }
    assert_eq!(stash.snapshot().entries.len(), MAX_ENTRIES);
    let remaining = futures::executor::block_on(keys()).unwrap();
    assert_eq!(remaining.len(), 1);
    assert!(remaining[0].record.contains(&next));
    h.run(stash.delete(next)).unwrap();
    assert!(futures::executor::block_on(keys()).unwrap().is_empty());
}

#[test]
fn a_missing_or_corrupt_stashed_image_leaves_the_prompt_and_other_images_restorable() {
    use t3_client::thread_views::composer::{target::ComposerTarget, web_content};
    let mut h = Harness::new("env");
    let runtime = stash_runtime(&h);
    let stash = runtime.prompt_stash(ComposerTarget::Thread(key()));
    h.settle();
    let drafts = runtime.composer_drafts();
    drafts
        .set_prompt(&key(), "Keep the prompt".into(), 0)
        .unwrap();
    drafts
        .update(|document| {
            let images = ["missing", "corrupt", "survives"]
                .map(|name| draft_image(name, &format!("{name}.gif"), STASH_GIF.into()));
            web_content::add_images(document, "env:thread", &images, false);
            Ok(())
        })
        .unwrap();
    h.run(stash.stash_current()).unwrap();
    let entry = stash.snapshot().entries[0].clone();
    let platform = h.platform.clone();
    let keys = futures::executor::block_on(
        platform.list(StorageArea::Ordinary, STASH_IMAGE_NAMESPACE.into()),
    )
    .unwrap();
    let damaged = keys
        .into_iter()
        .filter_map(|key| {
            if key.record.contains("missing") {
                Some(StorageWrite { key, value: None })
            } else if key.record.contains("corrupt") {
                Some(StorageWrite {
                    key,
                    value: Some(b"data:image/gif;base64,====".to_vec()),
                })
            } else {
                None
            }
        })
        .collect();
    futures::executor::block_on(platform.write(StorageArea::Ordinary, damaged)).unwrap();
    let restored = h.run(stash.restore(entry.id.clone()).unwrap()).unwrap();
    assert_eq!(&*drafts.view(&key()).prompt, "Keep the prompt");
    let document = drafts.document();
    let images = &document.borrow()["draftsByThreadKey"]["env:thread"]["images"];
    assert_eq!(images.as_array().unwrap().len(), 1);
    assert_eq!(images[0]["name"], "survives.gif");
    let notice = restored.notices[0].description.as_deref().unwrap();
    assert!(notice.contains("missing.gif"));
    assert!(notice.contains("corrupt.gif"));
    assert!(stash.snapshot().entries.is_empty());
    assert!(
        futures::executor::block_on(
            platform.list(StorageArea::Ordinary, STASH_IMAGE_NAMESPACE.into())
        )
        .unwrap()
        .is_empty()
    );
}

#[test]
fn restore_counts_unique_images_against_the_shared_attachment_limit() {
    use t3_client::thread_views::composer::{target::ComposerTarget, web_content};
    use t3_contracts::chat_attachment::PROVIDER_SEND_TURN_MAX_ATTACHMENTS;
    let mut h = Harness::new("env");
    let runtime = stash_runtime(&h);
    let target = ComposerTarget::Thread(key());
    let stash = runtime.prompt_stash(target.clone());
    h.settle();
    let drafts = runtime.composer_drafts();
    let staged = ["duplicate", "first", "overflow"]
        .map(|name| draft_image(name, &format!("{name}.gif"), STASH_GIF.into()));
    drafts
        .update(|document| {
            web_content::add_images(document, "env:thread", &staged, false);
            Ok(())
        })
        .unwrap();
    h.run(stash.stash_current()).unwrap();
    let entry = stash.snapshot().entries[0].clone();
    let mut existing = vec![draft_image("new-id", "duplicate.gif", STASH_GIF.into())];
    existing.extend((1..PROVIDER_SEND_TURN_MAX_ATTACHMENTS - 2).map(|n| {
        draft_image(
            &format!("current-{n}"),
            &format!("current-{n}.gif"),
            STASH_GIF.into(),
        )
    }));
    drafts
        .update(|document| {
            web_content::add_images(document, "env:thread", &existing, false);
            Ok(())
        })
        .unwrap();
    let attachments = runtime.composer_attachments(&target).unwrap();
    let _import = attachments.reserve_thread_import().unwrap();
    let restored = h.run(stash.restore(entry.id.clone()).unwrap()).unwrap();
    let document = drafts.document();
    let images = &document.borrow()["draftsByThreadKey"]["env:thread"]["images"];
    assert_eq!(
        images.as_array().unwrap().len(),
        PROVIDER_SEND_TURN_MAX_ATTACHMENTS - 1
    );
    assert_eq!(
        images.as_array().unwrap().last().unwrap()["name"],
        "first.gif"
    );
    let notice = restored.notices[0].description.as_deref().unwrap();
    assert!(notice.contains("overflow.gif"));
    assert!(!notice.contains("duplicate.gif"));
}

#[test]
fn legacy_stash_without_image_fields_restores_its_prompt() {
    use t3_client::thread_views::composer::{stash_service, target::ComposerTarget};
    let mut h = Harness::new("env");
    let platform = h.platform.clone();
    futures::executor::block_on(platform.write(
        StorageArea::Ordinary,
        vec![StorageWrite {
        key: stash_service::storage_key(),
        value: Some(serde_json::to_vec(&json!({"version":2,"state":{"entries":[
            {"id":"legacy","createdAt":"2026-01-01T00:00:00Z","prompt":"Older prompt"}
        ]}})).unwrap()),
    }],
    ))
    .unwrap();
    let runtime = stash_runtime(&h);
    let stash = runtime.prompt_stash(ComposerTarget::Thread(key()));
    h.settle();
    let restored = h.run(stash.restore("legacy".into()).unwrap()).unwrap();
    assert!(restored.notices.is_empty());
    assert_eq!(
        &*runtime.composer_drafts().view(&key()).prompt,
        "Older prompt"
    );
}

#[test]
fn overlapping_shortcuts_do_not_stash_the_same_image_draft_twice() {
    use t3_client::thread_views::composer::{target::ComposerTarget, web_content};
    let mut h = Harness::new("env");
    let held_yield = Rc::new(std::cell::RefCell::new(None));
    let platform = RefusingWrites {
        inner: h.platform.clone(),
        namespace: Default::default(),
        held_read: Default::default(),
        held_yield: held_yield.clone(),
    };
    let runtime = t3_client::composition::ClientRuntime::new(
        platform,
        t3_client::ClientStore::default(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        h.spawner(),
    );
    let stash = runtime.prompt_stash(ComposerTarget::Thread(key()));
    h.settle();
    let drafts = runtime.composer_drafts();
    drafts
        .update(|document| {
            let mut bytes = noise_png(1, 1);
            bytes.resize(1_000_000, 0);
            let mut image = draft_image("once", "once.png", png_data_url(&bytes));
            image["mimeType"] = json!("image/png");
            web_content::add_images(document, "env:thread", &[image], false);
            Ok(())
        })
        .unwrap();
    let delayed = h.platform.fake.defer_transaction();
    let first = stash.stash_current();
    h.spawn(async move {
        first.await.unwrap();
    });
    h.settle();
    let duplicate = stash.stash_current();
    h.spawn(async move {
        assert!(matches!(
            duplicate.await,
            Err(t3_client::ClientError::Cancelled)
        ));
    });
    h.settle();
    // The first stash has finished encoding and is waiting to commit. The queued
    // shortcut should reject its stale capture before it tries to encode again.
    let (_release_yield, next_yield) = futures::channel::oneshot::channel();
    *held_yield.borrow_mut() = Some(next_yield);
    delayed.send(()).unwrap();
    h.settle();
    assert!(
        held_yield.borrow().is_some(),
        "the stale image was re-encoded"
    );
    assert_eq!(stash.snapshot().entries.len(), 1);
    assert_eq!(
        futures::executor::block_on(
            h.platform
                .list(StorageArea::Ordinary, STASH_IMAGE_NAMESPACE.into())
        )
        .unwrap()
        .len(),
        1
    );
}

#[test]
fn stash_keeps_in_budget_images_in_order_and_reports_later_overflow() {
    use t3_client::thread_views::composer::{target::ComposerTarget, web_content};
    let mut h = Harness::new("env");
    let runtime = stash_runtime(&h);
    let stash = runtime.prompt_stash(ComposerTarget::Thread(key()));
    h.settle();
    let drafts = runtime.composer_drafts();
    drafts
        .update(|document| {
            let images = ["first", "second", "overflow", "small"].map(|name| {
                let data = if name == "small" {
                    STASH_GIF.to_owned()
                } else {
                    format!("data:image/gif;base64,{}", "A".repeat(1_200_000))
                };
                draft_image(name, &format!("{name}.gif"), data)
            });
            web_content::add_images(document, "env:thread", &images, false);
            Ok(())
        })
        .unwrap();
    h.run(stash.stash_current()).unwrap();
    let entry = stash.snapshot().entries[0].clone();
    let names: Vec<_> = entry
        .attachments
        .iter()
        .map(|image| image.name.as_str())
        .collect();
    assert_eq!(names, ["first.gif", "second.gif", "small.gif"]);
    assert_eq!(entry.dropped_image_names, ["overflow.gif"]);
    let restored = h.run(stash.restore(entry.id.clone()).unwrap()).unwrap();
    assert!(
        restored.notices[0]
            .description
            .as_deref()
            .unwrap()
            .contains("overflow.gif exceeded the stash size limit")
    );
}

#[test]
fn a_question_arriving_during_a_storage_read_blocks_stashing_but_allows_restore() {
    use std::cell::RefCell;
    use t3_client::thread_views::composer::{stash_service, target::ComposerTarget, web_content};
    let mut h = Harness::new("env");
    let held_read = Rc::new(RefCell::new(None));
    let platform = RefusingWrites {
        inner: h.platform.clone(),
        namespace: Default::default(),
        held_read: held_read.clone(),
        held_yield: Default::default(),
    };
    let runtime = t3_client::composition::ClientRuntime::new(
        platform,
        t3_client::ClientStore::default(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        h.spawner(),
    );
    h.run(runtime.pair(t3_client::connection::PairingInput {
        pairing_url: Some(format!("{}/pair#token=pairing-token", fake_server::ORIGIN)),
        ..Default::default()
    }))
    .unwrap();
    let key = ThreadKey {
        thread: ThreadId("t1".into()),
        ..key()
    };
    runtime.open_thread(&key);
    let stash = runtime.prompt_stash(ComposerTarget::Thread(key.clone()));
    h.settle();
    let drafts = runtime.composer_drafts();
    drafts.set_prompt(&key, "Parked image".into(), 0).unwrap();
    drafts
        .update(|document| {
            let image = draft_image("image", "image.gif", STASH_GIF.into());
            web_content::add_images(document, "env:t1", &[image], false);
            Ok(())
        })
        .unwrap();
    h.run(stash.stash_current()).unwrap();
    let entry = stash.snapshot().entries[0].clone();
    drafts.set_prompt(&key, "Current draft".into(), 0).unwrap();

    let store = runtime.store();
    let generation = store.snapshot().environments[&key.environment].session;
    let set_pending = |pending| {
        store.update_thread(&key, generation, |thread| {
            let projection = Rc::make_mut(thread.projection.as_mut().unwrap());
            projection.runtime_requests.clear();
            projection.turn_items.clear();
            if pending {
                projection.runtime_requests.push(serde_json::from_value(json!({"id":"request","nodeId":"node","providerTurnId":null,"nativeRequestRef":null,"kind":"user_input","status":"pending","responseCapability":{"type":"live","providerSessionId":"session"},"createdAt":"2026-01-01T00:00:00.000Z","resolvedAt":null})).unwrap());
                projection.turn_items.push(serde_json::from_value(json!({"type":"user_input_request","id":"input-item","threadId":"t1","runId":null,"nodeId":"node","providerThreadId":null,"providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"ordinal":0,"status":"running","title":null,"startedAt":null,"completedAt":null,"updatedAt":"2026-01-01T00:00:00.000Z","requestId":"request","questions":[{"id":"scope","header":"Scope","question":"Which scope?","options":[{"label":"Parser","description":"Parser only","value":"parser"}]}]})).unwrap());
            }
            true
        });
    };
    let (release, held) = futures::channel::oneshot::channel();
    *held_read.borrow_mut() = Some((stash_service::storage_key(), held));
    let operation = stash.stash_current();
    let (finish, result) = futures::channel::oneshot::channel();
    h.spawn(async move {
        finish.send(operation.await).unwrap();
    });
    h.settle();
    assert!(
        held_read.borrow().is_none(),
        "stash reached its storage read"
    );
    set_pending(true);
    assert!(stash.snapshot().question_pending);
    assert!(matches!(
        h.run(stash.stash_current()),
        Err(t3_client::ClientError::Cancelled)
    ));
    release.send(()).unwrap();
    assert!(matches!(
        h.run(result).unwrap(),
        Err(t3_client::ClientError::Cancelled)
    ));
    assert_eq!(stash.snapshot().entries[0].id, entry.id);
    assert_eq!(&*drafts.view_key("env:t1").prompt, "Current draft");

    let completion = h.run(stash.restore(entry.id.clone()).unwrap()).unwrap();
    assert!(completion.notices.is_empty());
    assert!(stash.snapshot().question_pending);
    assert_eq!(
        &*drafts.view_key("env:t1").prompt,
        "Current draft\n\nParked image"
    );
    set_pending(false);
    h.run(stash.stash_current()).unwrap();
    assert!(drafts.view_key("env:t1").prompt.is_empty());
}

fn stash_image_keys(h: &Harness) -> Vec<t3_client::platform::StorageKey> {
    futures::executor::block_on(
        h.platform
            .list(StorageArea::Ordinary, STASH_IMAGE_NAMESPACE.into()),
    )
    .unwrap()
}

fn seed_stash_entries(h: &Harness, entries: serde_json::Value) {
    use t3_client::thread_views::composer::stash_service;
    futures::executor::block_on(h.platform.write(
        StorageArea::Ordinary,
        vec![StorageWrite {
            key: stash_service::storage_key(),
            value: Some(
                serde_json::to_vec(&json!({"version":2,"state":{"entries":entries}})).unwrap(),
            ),
        }],
    ))
    .unwrap();
}

fn noise_png(width: u32, height: u32) -> Vec<u8> {
    let mut seed = 0x1234_5678_u32;
    let image = image::RgbaImage::from_fn(width, height, |_, _| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        image::Rgba(seed.to_le_bytes())
    });
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image)
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    out.into_inner()
}

fn png_data_url(bytes: &[u8]) -> String {
    use base64::Engine;
    format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

#[test]
fn restore_notice_lists_dropped_unreadable_image_overflow_file_overflow_then_expired() {
    use t3_client::thread_views::composer::{target::ComposerTarget, web_content};
    let mut h = Harness::new("env");
    h.server()
        .state
        .borrow_mut()
        .extra_methods
        .push(("assets.createUrl", t3_rpc::CallKind::Unary));
    seed_stash_entries(
        &h,
        json!([{"id":"order","createdAt":"2026-01-01T00:00:00Z","prompt":"Order",
            "attachments":[{"id":"overflow","name":"overflow.gif","mimeType":"image/gif",
                "sizeBytes":43,"dataUrl":STASH_GIF}],
            "files":[
                {"id":"file-0","name":"expired.txt","mimeType":"text/plain","sizeBytes":3,"attachmentId":"expired-0","environmentId":"env"},
                {"id":"file-1","name":"notes.txt","mimeType":"text/plain","sizeBytes":4,"attachmentId":"uploaded-1","environmentId":"env"},
                {"id":"file-2","name":"plan.txt","mimeType":"text/plain","sizeBytes":5,"attachmentId":"uploaded-2","environmentId":"env"},
                {"id":"file-1","name":"same-id.txt","mimeType":"text/plain","sizeBytes":6,"attachmentId":"uploaded-3","environmentId":"env"},
                {"id":"file-3","name":"notes.txt","mimeType":"text/plain","sizeBytes":4,"attachmentId":"uploaded-4","environmentId":"env"}],
            "droppedImageNames":["big.png"],"unreadableImageNames":["bad.png"]}]),
    );
    let runtime = stash_runtime(&h);
    let target = ComposerTarget::Thread(key());
    let stash = runtime.prompt_stash(target.clone());
    h.settle();
    let attachments = runtime.composer_attachments(&target).unwrap();
    let _import = attachments.reserve_thread_import().unwrap();
    h.run(runtime.pair(t3_client::connection::PairingInput {
        pairing_url: Some(format!("{}/pair#token=pairing-token", fake_server::ORIGIN)),
        ..Default::default()
    }))
    .unwrap();
    h.settle();
    let resource = |id: &str| t3_contracts::assets::AssetResource::Attachment {
        attachment_id: t3_contracts::base_schemas::TrimmedNonEmptyString(id.into()),
        file_name: None,
        mime_type: None,
        disposition: None,
        render_intent: None,
    };
    {
        let server = h.server();
        let mut state = server.state.borrow_mut();
        let script = state
            .rpc_script
            .entry("assets.createUrl".into())
            .or_default();
        script.push_back(Err(
            json!({"_tag":"AssetAttachmentNotFoundError","resource":resource("expired-0")}),
        ));
        for _ in 0..4 {
            script.push_back(Ok(
                json!({"relativeUrl":"/api/assets/signed?token=abc","expiresAt":4102444800000_i64}),
            ));
        }
    }
    let drafts = runtime.composer_drafts();
    let full: Vec<_> = (0..98)
        .map(|n| draft_image(&format!("c{n}"), &format!("c{n}.gif"), STASH_GIF.into()))
        .collect();
    drafts
        .update(|document| {
            web_content::add_images(document, "env:thread", &full, false);
            Ok(())
        })
        .unwrap();
    assert_eq!(attachments.remaining_slots(), 1);
    let restored = h.run(stash.restore("order".into()).unwrap()).unwrap();
    let document = drafts.document();
    let draft = &document.borrow()["draftsByThreadKey"]["env:thread"];
    assert_eq!(draft["images"].as_array().unwrap().len(), 98);
    let files = draft["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["name"], "expired.txt");
    assert!(files[0]["uploadedAttachmentId"].is_null());
    assert_eq!(restored.notices.len(), 1);
    assert_eq!(
        restored.notices[0].title,
        "Some attachments were not restored"
    );
    let description = restored.notices[0].description.as_deref().unwrap();
    assert_eq!(
        description,
        "big.png exceeded the stash size limit when this prompt was saved. \
         bad.png could not be read when this prompt was saved. \
         overflow.gif could not be restored: the composer is at its 100-attachment limit. \
         notes.txt, plan.txt could not be restored: the composer is at its 100-attachment limit. \
         expired.txt: stashed files are kept for 24 hours and this upload expired. Attach the file again."
    );
}

#[test]
fn edits_during_compression_keep_the_draft_and_leave_the_stash_unchanged() {
    use t3_client::thread_views::composer::{target::ComposerTarget, web_content};
    let mut h = Harness::new("env");
    let held_yield = Rc::new(std::cell::RefCell::new(None));
    let platform = RefusingWrites {
        inner: h.platform.clone(),
        namespace: Default::default(),
        held_read: Default::default(),
        held_yield: held_yield.clone(),
    };
    let runtime = t3_client::composition::ClientRuntime::new(
        platform,
        t3_client::ClientStore::default(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        h.spawner(),
    );
    let stash = runtime.prompt_stash(ComposerTarget::Thread(key()));
    h.settle();
    let drafts = runtime.composer_drafts();
    let png = png_data_url(&noise_png(700, 700));
    assert!(png.len() > 1_300_000);
    drafts.set_prompt(&key(), "Parked".into(), 0).unwrap();
    drafts
        .update(|document| {
            let mut image = draft_image("big", "big.png", STASH_GIF.into());
            image["dataUrl"] = json!(png);
            image["previewUrl"] = json!(png);
            image["mimeType"] = json!("image/png");
            web_content::add_images(document, "env:thread", &[image], false);
            Ok(())
        })
        .unwrap();
    let (release, held) = futures::channel::oneshot::channel();
    *held_yield.borrow_mut() = Some(held);
    let operation = stash.stash_current();
    let (finish, result) = futures::channel::oneshot::channel();
    h.spawn(async move {
        finish.send(operation.await.map(|_| ())).unwrap();
    });
    h.settle();
    assert!(
        held_yield.borrow().is_none(),
        "compression reached its yield"
    );
    // The user keeps typing while the image is being re-encoded.
    drafts
        .set_prompt(&key(), "Parked and edited".into(), 0)
        .unwrap();
    release.send(()).unwrap();
    h.settle();
    let result = futures::executor::block_on(result).unwrap();
    assert!(matches!(result, Err(t3_client::ClientError::Cancelled)));
    assert!(stash.snapshot().entries.is_empty());
    assert!(stash_image_keys(&h).is_empty());
    assert_eq!(&*drafts.view(&key()).prompt, "Parked and edited");
    assert_eq!(
        drafts.document().borrow()["draftsByThreadKey"]["env:thread"]["images"][0]["id"],
        "big"
    );
}

#[test]
fn a_committed_stash_removes_only_the_content_it_captured() {
    use t3_client::thread_views::composer::{target::ComposerTarget, web_content};

    let file = |id: &str| {
        json!({"id":id,"type":"file","name":format!("{id}.txt"),"sizeBytes":1,
            "mimeType":"text/plain","file":"memory","uploadedAttachmentId":format!("asset-{id}"),
            "uploadEnvironmentId":"env"})
    };
    let context = |id: &str| {
        json!({"version":1,"kind":"thread","contextId":format!("thread_{id}"),
            "label":id,"title":id,"threadId":id,"environmentId":"env"})
    };
    let reply = |id: &str| {
        json!({"version":1,"kind":"response","contextId":format!("response_{id}"),
            "label":id,"itemId":id,"citation":{"version":1,"environmentId":"env",
                "threadId":"a","messageId":id,"text":"quote","start":0,"end":5,
                "prefix":"","suffix":""}})
    };
    let old_chip = "[Old](t3-context://v1/thread/thread_old)";
    let new_chip = "[New](t3-context://v1/thread/thread_new)";
    let old_file = "[old.txt](t3-context://v1/file/file_old)";
    let new_file = "[later.txt](t3-context://v1/file/file_later)";
    let parked = format!("{old_chip} {old_file} Window a");
    let edited = format!("{old_chip} {old_file} {new_chip} {new_file} Window a edited 📝");
    for (edit_prompt, add_image) in [(false, true), (true, true), (true, false)] {
        let mut h = Harness::new("env");
        let runtime = stash_runtime(&h);
        let thread = window_thread("a");
        let stash = runtime.prompt_stash(ComposerTarget::Thread(thread.clone()));
        h.settle();
        seed_window_draft(&runtime, "a");
        let drafts = runtime.composer_drafts();
        drafts.set_prompt(&thread, parked.clone(), 0).unwrap();
        drafts
            .update(|document| {
                web_content::add_files(document, "env:a", &[file("old")], false, false);
                let draft = &mut document["draftsByThreadKey"]["env:a"];
                draft["threadContexts"] = json!([context("old")]);
                draft["replyTo"] = reply("old");
                Ok(())
            })
            .unwrap();
        let flush = drafts.clone();
        h.run(async move { flush.flush().await }).unwrap();
        let release = h.platform.fake.defer_transaction();
        let operation = stash.stash_current();
        let (finish, mut result) = futures::channel::oneshot::channel();
        h.spawn(async move { finish.send(operation.await).unwrap() });
        h.settle();
        assert!(result.try_recv().unwrap().is_none());
        assert!(stash.snapshot().entries.is_empty());

        if edit_prompt {
            drafts
                .set_prompt(&thread, edited.clone(), edited.encode_utf16().count())
                .unwrap();
        } else {
            drafts
                .set_prompt(&thread, parked.clone(), parked.encode_utf16().count())
                .unwrap();
        }
        drafts
            .update(|document| {
                if add_image {
                    let later = draft_image("later", "later.gif", STASH_GIF.into());
                    web_content::add_images(document, "env:a", &[later], false);
                }
                if edit_prompt {
                    web_content::add_files(document, "env:a", &[file("later")], false, false);
                    let draft = &mut document["draftsByThreadKey"]["env:a"];
                    draft["threadContexts"]
                        .as_array_mut()
                        .unwrap()
                        .push(context("new"));
                }
                document["draftsByThreadKey"]["env:a"]["replyTo"] = reply("new");
                Ok(())
            })
            .unwrap();
        release.send(()).unwrap();
        h.settle();
        result
            .try_recv()
            .unwrap()
            .expect("stash committed")
            .unwrap();

        let entries = stash.snapshot().entries;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].prompt, parked);
        assert_eq!(entries[0].files.as_ref().unwrap()[0].id, "old");
        let records = entries[0].metadata["records"].as_array().unwrap();
        assert_eq!(records.len(), 2);
        assert!(
            records
                .iter()
                .any(|record| record["contextId"] == "thread_old")
        );
        assert!(
            records
                .iter()
                .any(|record| record["contextId"] == "response_old")
        );
        assert_eq!(entries[0].attachments.len(), 1);
        assert_eq!(entries[0].attachments[0].id, "a");
        assert_eq!(stash_image_keys(&h).len(), 1);
        let reloaded = stash_runtime(&h);
        h.settle();
        for drafts in [drafts, reloaded.composer_drafts()] {
            let draft = drafts.view(&thread);
            assert_eq!(&*draft.prompt, if edit_prompt { &edited } else { "" });
            assert_eq!(draft.cursor, draft.prompt.encode_utf16().count());
            let document = drafts.document();
            let document = document.borrow();
            let draft = &document["draftsByThreadKey"]["env:a"];
            for field in ["images", "persistedAttachments"] {
                let ids: Vec<_> = draft[field]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|image| image["id"].as_str().unwrap())
                    .collect();
                assert_eq!(ids, if add_image { &["later"][..] } else { &[] }, "{field}");
            }
            assert_eq!(draft["replyTo"]["contextId"], "response_new");
            if edit_prompt {
                let contexts = draft["threadContexts"].as_array().unwrap();
                assert_eq!(contexts.len(), 2);
                for id in ["thread_old", "thread_new"] {
                    assert!(contexts.iter().any(|record| record["contextId"] == id));
                }
                assert_eq!(draft["files"][0]["id"], "later");
                assert_eq!(draft["files"].as_array().unwrap().len(), 1);
            } else {
                assert!(draft["threadContexts"].as_array().is_none_or(Vec::is_empty));
                assert!(draft["files"].as_array().is_none_or(Vec::is_empty));
            }
        }
    }
}

#[test]
fn a_plain_stash_clears_contexts_and_image_persistence_markers() {
    use t3_client::thread_views::composer::target::ComposerTarget;
    let mut h = Harness::new("env");
    let runtime = stash_runtime(&h);
    let stash = runtime.prompt_stash(ComposerTarget::Thread(window_thread("a")));
    h.settle();
    seed_window_draft(&runtime, "a");
    let drafts = runtime.composer_drafts();
    drafts
        .update(|document| {
            let draft = &mut document["draftsByThreadKey"]["env:a"];
            draft["terminalContexts"] = json!([{"id":"term","threadId":"a","terminalId":"terminal","terminalLabel":"Terminal","lineStart":1,"lineEnd":2,"text":"first\nsecond\n"}]);
            draft["previewAnnotations"] = json!([{"id":"shot","pageUrl":"https://example.com","pageTitle":null,"comment":"Fix this","elements":[],"regions":[],"strokes":[],"styleChanges":[],"screenshot":null,"createdAt":"2026-01-01T00:00:00.000Z"}]);
            draft["runtimeMode"] = json!("full-access");
            draft["nonPersistedImageIds"] = json!(["a"]);
            Ok(())
        })
        .unwrap();
    h.run(stash.stash_current()).unwrap();
    let entries = stash.snapshot().entries;
    let records: Vec<_> = entries[0].metadata["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["contextId"].clone())
        .collect();
    let document = drafts.document();
    let document = document.borrow();
    let draft = &document["draftsByThreadKey"]["env:a"];
    assert_eq!(draft["runtimeMode"], "full-access");
    assert!(records.contains(&json!("terminal_term")));
    assert!(records.contains(&json!("preview-annotation_shot")));
    assert!(
        draft["nonPersistedImageIds"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
    assert!(
        draft["terminalContexts"]
            .as_array()
            .is_none_or(Vec::is_empty),
        "terminal context left in the composer"
    );
    assert!(
        draft["previewAnnotations"]
            .as_array()
            .is_none_or(Vec::is_empty),
        "preview annotation left in the composer"
    );
}

#[test]
fn editing_or_pasting_a_context_chip_during_the_stash_keeps_it_and_the_caret() {
    use t3_client::thread_views::composer::target::ComposerTarget;

    let chip = "[Old](t3-context://v1/thread/thread_old)";
    let with_chip = format!("Window a see {chip} ok");
    let typed = format!("{with_chip}, and more📝 tail");
    let pasted = format!("Window a also {chip}");
    for (original, edited, tail) in [
        (with_chip.as_str(), typed.as_str(), " tail"),
        ("Window a", pasted.as_str(), ""),
    ] {
        let mut h = Harness::new("env");
        let runtime = stash_runtime(&h);
        let thread = window_thread("a");
        let stash = runtime.prompt_stash(ComposerTarget::Thread(thread.clone()));
        h.settle();
        seed_window_draft(&runtime, "a");
        let drafts = runtime.composer_drafts();
        drafts.set_prompt(&thread, original.into(), 0).unwrap();
        drafts
            .update(|document| {
                document["draftsByThreadKey"]["env:a"]["threadContexts"] = json!([
                    {"version":1,"kind":"thread","contextId":"thread_old","label":"Old",
                     "title":"Old","threadId":"old","environmentId":"env"}
                ]);
                Ok(())
            })
            .unwrap();
        let release = h.platform.fake.defer_transaction();
        let operation = stash.stash_current();
        let (finish, mut result) = futures::channel::oneshot::channel();
        h.spawn(async move { finish.send(operation.await).unwrap() });
        h.settle();
        assert!(result.try_recv().unwrap().is_none());
        let caret = edited.strip_suffix(tail).unwrap().encode_utf16().count();
        drafts.set_prompt(&thread, edited.into(), caret).unwrap();
        release.send(()).unwrap();
        h.settle();
        result
            .try_recv()
            .unwrap()
            .expect("stash committed")
            .unwrap();

        assert_eq!(stash.snapshot().entries[0].prompt, original);
        assert_eq!(stash.snapshot().entries[0].attachments[0].id, "a");
        let reloaded = stash_runtime(&h);
        h.settle();
        for drafts in [drafts, reloaded.composer_drafts()] {
            let view = drafts.view(&thread);
            assert_eq!(&*view.prompt, edited);
            assert_eq!(view.cursor, caret);
            let document = drafts.document();
            let doc = document.borrow();
            let draft = &doc["draftsByThreadKey"]["env:a"];
            assert_eq!(draft["threadContexts"][0]["contextId"], "thread_old");
            assert!(draft["images"].as_array().is_none_or(Vec::is_empty));
        }
    }
}

#[test]
fn stashing_does_not_overwrite_a_newer_saved_draft_from_another_window() {
    use t3_client::thread_views::composer::target::ComposerTarget;

    let mut h = Harness::new("env");
    let first = stash_runtime(&h);
    let thread = window_thread("a");
    let target = ComposerTarget::Thread(thread.clone());
    let stash = first.prompt_stash(target.clone());
    h.settle();
    seed_window_draft(&first, "a");
    let first_drafts = first.composer_drafts();
    let flush = first_drafts.clone();
    h.run(async move { flush.flush().await }).unwrap();
    let other = stash_runtime(&h);
    h.settle();

    let release = h.platform.fake.defer_transaction();
    let operation = stash.stash_current();
    let (finish, mut result) = futures::channel::oneshot::channel();
    h.spawn(async move { finish.send(operation.await).unwrap() });
    h.settle();
    assert!(result.try_recv().unwrap().is_none());
    let other_drafts = other.composer_drafts();
    other_drafts
        .set_prompt(&thread, "Other window".into(), 12)
        .unwrap();
    h.run(async move { other_drafts.flush().await }).unwrap();
    release.send(()).unwrap();
    h.settle();
    assert!(matches!(
        result.try_recv().unwrap(),
        Some(Err(t3_client::ClientError::Cancelled))
    ));
    assert_eq!(&*first_drafts.view(&thread).prompt, "Window a");
    assert!(stash.snapshot().entries.is_empty());
    assert!(stash_image_keys(&h).is_empty());

    let reloaded = stash_runtime(&h);
    h.settle();
    assert_eq!(
        &*reloaded.composer_drafts().view(&thread).prompt,
        "Other window"
    );
}

#[test]
fn simultaneous_window_stashes_both_commit_with_their_images() {
    run_two_window_stash_race(false);
}

#[test]
fn storage_conflict_does_not_retry_if_the_draft_was_edited() {
    run_two_window_stash_race(true);
}

fn window_thread(name: &str) -> ThreadKey {
    ThreadKey {
        thread: ThreadId(name.into()),
        ..key()
    }
}

fn seed_window_draft(
    runtime: &t3_client::composition::ClientRuntime<fake_server::TestPlatform>,
    name: &str,
) {
    use t3_client::thread_views::composer::web_content;
    let drafts = runtime.composer_drafts();
    drafts
        .set_prompt(&window_thread(name), format!("Window {name}"), 0)
        .unwrap();
    drafts
        .update(|document| {
            let image = draft_image(name, &format!("{name}.gif"), STASH_GIF.into());
            web_content::add_images(document, &format!("env:{name}"), &[image], false);
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_second_storage_conflict_abandons_stashing_with_the_draft_intact() {
    use t3_client::thread_views::composer::target::ComposerTarget;
    let mut h = Harness::new("env");
    let window_a = stash_runtime(&h);
    let window_b = stash_runtime(&h);
    let window_c = stash_runtime(&h);
    let stash_a = window_a.prompt_stash(ComposerTarget::Thread(window_thread("a")));
    let stash_b = window_b.prompt_stash(ComposerTarget::Thread(window_thread("b")));
    let stash_c = window_c.prompt_stash(ComposerTarget::Thread(window_thread("c")));
    h.settle();
    for (runtime, name) in [(&window_a, "a"), (&window_b, "b"), (&window_c, "c")] {
        seed_window_draft(runtime, name);
    }
    let drafts = window_a.composer_drafts();
    let original = drafts.document().borrow()["draftsByThreadKey"]["env:a"].clone();
    let first = h.platform.fake.defer_transaction();
    let operation = stash_a.stash_current();
    let (finish, mut result) = futures::channel::oneshot::channel();
    h.spawn(async move {
        finish.send(operation.await).unwrap();
    });
    h.settle();
    h.run(stash_b.stash_current()).unwrap();
    let second = h.platform.fake.defer_transaction();
    first.send(()).unwrap();
    h.settle();
    h.run(stash_c.stash_current()).unwrap();
    let third = h.platform.fake.defer_transaction();
    second.send(()).unwrap();
    h.settle();
    let outcome = result
        .try_recv()
        .unwrap()
        .expect("a third attempt would be waiting on the armed transaction");
    assert!(matches!(outcome, Err(t3_client::ClientError::Cancelled)));
    third.send(()).unwrap();
    assert_eq!(
        drafts.document().borrow()["draftsByThreadKey"]["env:a"],
        original
    );

    let reloaded = stash_runtime(&h).prompt_stash(ComposerTarget::Thread(window_thread("a")));
    h.settle();
    let entries = reloaded.snapshot().entries;
    let prompts: Vec<_> = entries.iter().map(|entry| entry.prompt.as_str()).collect();
    assert_eq!(prompts, ["Window c", "Window b"]);
    let mut expected_keys = entries
        .iter()
        .flat_map(|entry| {
            entry.attachments.iter().map(|image| {
                t3_client::platform::StorageKey::new(
                    STASH_IMAGE_NAMESPACE,
                    None,
                    json!([entry.id, image.id]).to_string(),
                )
            })
        })
        .collect::<Vec<_>>();
    let mut stored_keys = stash_image_keys(&h);
    expected_keys.sort();
    stored_keys.sort();
    assert_eq!(stored_keys, expected_keys);
}

fn run_two_window_stash_race(edit_first_window: bool) {
    use t3_client::thread_views::composer::target::ComposerTarget;
    let mut h = Harness::new("env");
    let window_a = stash_runtime(&h);
    let window_b = stash_runtime(&h);
    let stash_a = window_a.prompt_stash(ComposerTarget::Thread(window_thread("a")));
    let stash_b = window_b.prompt_stash(ComposerTarget::Thread(window_thread("b")));
    h.settle();
    seed_window_draft(&window_a, "a");
    seed_window_draft(&window_b, "b");
    let delayed = h.platform.fake.defer_transaction();
    let first = stash_a.stash_current();
    let (finish, result_a) = futures::channel::oneshot::channel();
    h.spawn(async move {
        finish.send(first.await.map(|_| ())).unwrap();
    });
    h.settle();
    h.run(stash_b.stash_current()).unwrap();
    let a_drafts = window_a.composer_drafts();
    if edit_first_window {
        a_drafts
            .set_prompt(&window_thread("a"), "Window a, edited".into(), 0)
            .unwrap();
    }
    delayed.send(()).unwrap();
    h.settle();
    let result = futures::executor::block_on(result_a).unwrap();
    if edit_first_window {
        assert!(matches!(result, Err(t3_client::ClientError::Cancelled)));
        assert_eq!(
            &*a_drafts.view(&window_thread("a")).prompt,
            "Window a, edited"
        );
        let reloaded = stash_runtime(&h).prompt_stash(ComposerTarget::Thread(window_thread("a")));
        h.settle();
        let entries = reloaded.snapshot().entries;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].prompt, "Window b");
        assert_eq!(stash_image_keys(&h).len(), 1);
        return;
    }
    result.unwrap();
    assert!(
        window_a
            .composer_drafts()
            .view(&window_thread("a"))
            .prompt
            .is_empty()
    );
    assert!(
        window_b
            .composer_drafts()
            .view(&window_thread("b"))
            .prompt
            .is_empty()
    );
    let snapshot = stash_a.snapshot();
    let prompts: Vec<_> = snapshot
        .entries
        .iter()
        .map(|entry| entry.prompt.as_str())
        .collect();
    assert_eq!(prompts, ["Window a", "Window b"]);
    assert!(
        snapshot
            .entries
            .iter()
            .all(|entry| entry.attachments.len() == 1)
    );
    assert_eq!(stash_image_keys(&h).len(), 2);
}

#[test]
fn images_over_the_decoded_byte_budget_are_dropped_as_too_large() {
    use t3_client::thread_views::composer::{target::ComposerTarget, web_content};
    // A PNG header claiming 8193×8192 RGBA (over the 256 MiB decode budget), padded past the 1.3M-char budget.
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let chunk = |png: &mut Vec<u8>, kind: &[u8], data: &[u8]| {
        png.extend((data.len() as u32).to_be_bytes());
        let mut crc = crc32fast::Hasher::new();
        crc.update(kind);
        crc.update(data);
        png.extend(kind);
        png.extend(data);
        png.extend(crc.finalize().to_be_bytes());
    };
    let mut ihdr = Vec::new();
    ihdr.extend(8_193_u32.to_be_bytes());
    ihdr.extend(8_192_u32.to_be_bytes());
    ihdr.extend([8, 6, 0, 0, 0]);
    chunk(&mut png, b"IHDR", &ihdr);
    chunk(&mut png, b"IDAT", &[0x78, 0x9c, 0x03, 0x00]);
    chunk(&mut png, b"IEND", &[]);
    png.resize(1_000_000, 0);
    let url = png_data_url(&png);
    assert!(url.len() > 1_300_000);
    let mut h = Harness::new("env");
    let runtime = stash_runtime(&h);
    let stash = runtime.prompt_stash(ComposerTarget::Thread(key()));
    h.settle();
    let drafts = runtime.composer_drafts();
    drafts.set_prompt(&key(), "Bomb".into(), 0).unwrap();
    drafts
        .update(|document| {
            let mut image = draft_image("bomb", "bomb.png", STASH_GIF.into());
            image["dataUrl"] = json!(url);
            image["previewUrl"] = json!(url);
            image["mimeType"] = json!("image/png");
            web_content::add_images(document, "env:thread", &[image], false);
            Ok(())
        })
        .unwrap();
    h.run(stash.stash_current()).unwrap();
    let entry = stash.snapshot().entries[0].clone();
    assert_eq!(entry.dropped_image_names, ["bomb.png"]);
    assert!(entry.attachments.is_empty());
    assert!(stash_image_keys(&h).is_empty());
}

#[test]
fn oversized_stored_images_are_skipped_while_the_prompt_restores() {
    use t3_client::platform::StorageKey;
    use t3_client::thread_views::composer::target::ComposerTarget;
    let mut h = Harness::new("env");
    seed_stash_entries(
        &h,
        json!([{"id":"big","createdAt":"2026-01-01T00:00:00Z","prompt":"Big row",
            "attachments":[{"id":"img","name":"huge.gif","mimeType":"image/gif","sizeBytes":43,"dataUrl":""}],
            "droppedImageNames":[]}]),
    );
    let huge = format!("data:image/gif;base64,{}", "A".repeat(1_400_000));
    futures::executor::block_on(h.platform.write(
        StorageArea::Ordinary,
        vec![StorageWrite {
            key: StorageKey::new(
                STASH_IMAGE_NAMESPACE,
                None,
                json!(["big", "img"]).to_string(),
            ),
            value: Some(huge.into_bytes()),
        }],
    ))
    .unwrap();
    let runtime = stash_runtime(&h);
    let stash = runtime.prompt_stash(ComposerTarget::Thread(key()));
    h.settle();
    let restored = h.run(stash.restore("big".into()).unwrap()).unwrap();
    let drafts = runtime.composer_drafts();
    assert_eq!(&*drafts.view(&key()).prompt, "Big row");
    assert!(
        drafts.document().borrow()["draftsByThreadKey"]["env:thread"]["images"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
    assert!(
        restored.notices[0]
            .description
            .as_deref()
            .unwrap()
            .contains("huge.gif could not be read from the stash.")
    );
    assert!(stash_image_keys(&h).is_empty());
}

#[test]
fn recompressed_jpeg_restores_pixels_in_exif_orientation() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use t3_client::thread_views::composer::{target::ComposerTarget, web_content};

    let pixels = image::RgbImage::from_fn(32, 16, |x, _| {
        image::Rgb(if x < 16 { [240, 20, 20] } else { [20, 20, 240] })
    });
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 95)
        .encode_image(&pixels)
        .unwrap();
    // APP1 EXIF orientation 6 rotates the red left half to the top.
    let exif = b"\xff\xe1\x00\x22Exif\0\0II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
    jpeg.splice(2..2, exif.iter().copied());
    // Padding after the JPEG makes the stash recompress the small asymmetric fixture.
    jpeg.resize(1_000_000, 0);
    let encoded = format!("data:image/jpeg;base64,{}", STANDARD.encode(jpeg));
    let mut original = draft_image("rotate", "rotate.jpg", encoded);
    original["mimeType"] = json!("image/jpeg");

    let mut h = Harness::new("env");
    let runtime = stash_runtime(&h);
    let stash = runtime.prompt_stash(ComposerTarget::Thread(key()));
    h.settle();
    let drafts = runtime.composer_drafts();
    drafts
        .update(|document| {
            web_content::add_images(document, "env:thread", &[original], false);
            Ok(())
        })
        .unwrap();
    h.run(stash.stash_current()).unwrap();
    let id = stash.snapshot().entries[0].id.clone();
    let result = h.run(stash.restore(id).unwrap()).unwrap();
    assert!(result.notices.is_empty());
    let document = drafts.document();
    let raw = document.borrow();
    let restored = &raw["draftsByThreadKey"]["env:thread"]["images"][0];
    assert_eq!(restored["mimeType"], "image/webp");
    let data = restored["dataUrl"]
        .as_str()
        .unwrap()
        .split_once(',')
        .unwrap()
        .1;
    let pixels = image::load_from_memory(&STANDARD.decode(data).unwrap())
        .unwrap()
        .into_rgb8();
    assert_eq!(pixels.dimensions(), (16, 32));
    let [red, _, blue] = pixels.get_pixel(8, 4).0;
    assert!(red > 180 && blue < 80, "red should be on top");
    let [red, _, blue] = pixels.get_pixel(8, 27).0;
    assert!(blue > 180 && red < 80, "blue should be on the bottom");
}

#[test]
fn an_edit_back_to_the_saved_draft_during_a_stash_is_kept() {
    use t3_client::thread_views::composer::{target::ComposerTarget, web_content};
    let mut h = Harness::new("env");
    let runtime = stash_runtime(&h);
    let thread = window_thread("a");
    let stash = runtime.prompt_stash(ComposerTarget::Thread(thread.clone()));
    h.settle();
    let drafts = runtime.composer_drafts();
    drafts.set_prompt(&thread, "Hi".into(), 2).unwrap();
    let flush = drafts.clone();
    h.run(async move { flush.flush().await }).unwrap();
    drafts.set_prompt(&thread, "Hi there".into(), 8).unwrap();
    drafts
        .update(|document| {
            let image = draft_image("a", "a.gif", STASH_GIF.into());
            web_content::add_images(document, "env:a", &[image], false);
            Ok(())
        })
        .unwrap();
    let release = h.platform.fake.defer_transaction();
    let operation = stash.stash_current();
    let (finish, mut result) = futures::channel::oneshot::channel();
    h.spawn(async move { finish.send(operation.await).unwrap() });
    h.settle();
    assert!(result.try_recv().unwrap().is_none());

    // The user types the last saved text back while the stash write is held.
    drafts.set_prompt(&thread, "Hi".into(), 2).unwrap();
    release.send(()).unwrap();
    h.settle();
    result
        .try_recv()
        .unwrap()
        .expect("stash committed")
        .unwrap();

    assert_eq!(stash.snapshot().entries[0].prompt, "Hi there");
    let reloaded = stash_runtime(&h);
    h.settle();
    for drafts in [drafts, reloaded.composer_drafts()] {
        assert_eq!(&*drafts.view(&thread).prompt, "Hi");
    }
}

#[test]
fn a_plain_stash_moves_the_reply_into_the_entry() {
    use t3_client::thread_views::composer::target::ComposerTarget;
    let mut h = Harness::new("env");
    let runtime = stash_runtime(&h);
    let thread = window_thread("a");
    let stash = runtime.prompt_stash(ComposerTarget::Thread(thread.clone()));
    h.settle();
    seed_window_draft(&runtime, "a");
    let drafts = runtime.composer_drafts();
    drafts
        .update(|document| {
            document["draftsByThreadKey"]["env:a"]["replyTo"] = json!({
                "version": 1, "kind": "response", "contextId": "response_old",
                "label": "Response", "itemId": "item",
                "citation": {"version": 1, "environmentId": "env", "threadId": "a",
                    "messageId": "message", "text": "quote", "start": 0, "end": 5,
                    "prefix": "", "suffix": ""},
            });
            Ok(())
        })
        .unwrap();
    h.run(stash.stash_current()).unwrap();

    let records = &stash.snapshot().entries[0].metadata["records"];
    assert!(
        records
            .as_array()
            .unwrap()
            .iter()
            .any(|record| record["contextId"] == "response_old")
    );
    let reloaded = stash_runtime(&h);
    h.settle();
    for drafts in [drafts, reloaded.composer_drafts()] {
        let document = drafts.document();
        assert!(document.borrow()["draftsByThreadKey"]["env:a"]["replyTo"].is_null());
    }
}

#[test]
fn a_draft_another_window_saves_after_a_stash_reaches_this_window() {
    use t3_client::thread_views::composer::target::ComposerTarget;
    let mut h = Harness::new("env");
    let runtime = stash_runtime(&h);
    let thread = window_thread("a");
    let stash = runtime.prompt_stash(ComposerTarget::Thread(thread.clone()));
    h.settle();
    seed_window_draft(&runtime, "a");
    let drafts = runtime.composer_drafts();
    let flush = drafts.clone();
    h.run(async move { flush.flush().await }).unwrap();
    h.run(stash.stash_current()).unwrap();
    assert_eq!(&*drafts.view(&thread).prompt, "");

    let other = stash_runtime(&h);
    h.settle();
    let other_drafts = other.composer_drafts();
    other_drafts
        .set_prompt(&thread, "From b".into(), 6)
        .unwrap();
    h.run(async move { other_drafts.flush().await }).unwrap();
    let load = drafts.clone();
    h.run(async move { load.load().await }).unwrap();
    assert_eq!(&*drafts.view(&thread).prompt, "From b");
}

type WindowDrafts = ComposerDraftService<fake_server::TestPlatform>;

fn saved_window_document(h: &Harness) -> Option<SavedDraftDocument> {
    let bytes = futures::executor::block_on(
        h.platform
            .get(StorageArea::Ordinary, storage_key(DraftFormat::Web)),
    )
    .unwrap()?;
    Some(SavedDraftDocument::decode_web(&bytes).unwrap())
}

fn saved_window_draft(h: &Harness, id: &str) -> Option<serde_json::Value> {
    saved_window_document(h)?.state()["draftsByThreadKey"]
        .get(id)
        .cloned()
}

fn flush_window_drafts<P: t3_client::platform::Platform + 'static>(
    h: &mut Harness,
    drafts: &Rc<ComposerDraftService<P>>,
) {
    let drafts = drafts.clone();
    h.run(async move { drafts.flush().await }).unwrap();
}

#[derive(Clone, Copy, Debug)]
enum SavedStashDraft {
    ModeOnly,
    ReopenedTextWithMode,
    TextOnly,
    NeverSaved,
    FullDraft,
}

#[derive(Clone, Copy, Debug)]
enum StashDraftEdit {
    None,
    TextDuringWrite,
    FullDraftDuringWrite,
    ModeBeforeWrite,
}

fn set_stash_draft_content(drafts: &WindowDrafts, id: &str) -> String {
    use t3_client::thread_views::composer::web_content;

    drafts
        .update(|document| {
            let image = draft_image(id, &format!("{id}.gif"), STASH_GIF.into());
            web_content::add_images(document, "env:a", &[image], false);
            let file = json!({
                "id":id,"type":"file","name":format!("{id}.txt"),"sizeBytes":1,
                "mimeType":"text/plain","file":"memory","uploadedAttachmentId":format!("asset-{id}"),
                "uploadEnvironmentId":"env"
            });
            web_content::add_files(document, "env:a", &[file], false, false);
            let draft = &mut document["draftsByThreadKey"]["env:a"];
            draft["threadContexts"] = json!([
                {"version":1,"kind":"thread","contextId":format!("thread_{id}"),
                 "label":id,"title":id,"threadId":id,"environmentId":"env"}
            ]);
            draft["replyTo"] = json!({
                "version":1,"kind":"response","contextId":format!("response_{id}"),
                "label":id,"itemId":id,"citation":{"version":1,"environmentId":"env",
                    "threadId":"a","messageId":id,"text":"quote","start":0,"end":5,
                    "prefix":"","suffix":""}
            });
            draft["interactionMode"] = json!("plan");
            Ok(())
        })
        .unwrap();
    let prompt = format!(
        "{id} [Context](t3-context://v1/thread/thread_{id}) [File](t3-context://v1/file/file_{id}) end"
    );
    drafts
        .set_prompt(&window_thread("a"), prompt.clone(), 2)
        .unwrap();
    prompt
}

fn check_remote_draft_after_failed_stash_flush(seed: SavedStashDraft, edit: StashDraftEdit) {
    use t3_client::thread_views::composer::{target::ComposerTarget, web_models};
    use t3_contracts::provider_policy::RuntimeMode;

    let mut h = Harness::new("env");
    let mut window = stash_runtime(&h);
    h.settle();
    let thread = window_thread("a");
    let drafts = window.composer_drafts();
    let keeps_mode = matches!(
        seed,
        SavedStashDraft::ModeOnly
            | SavedStashDraft::ReopenedTextWithMode
            | SavedStashDraft::FullDraft
    );
    let set_mode = |drafts: &WindowDrafts, mode| {
        drafts
            .update(|document| {
                web_models::set_runtime_mode(document, "env:a", Some(mode));
                Ok(())
            })
            .unwrap();
    };
    if keeps_mode {
        set_mode(&drafts, RuntimeMode::FullAccess);
    }
    match seed {
        SavedStashDraft::TextOnly | SavedStashDraft::ReopenedTextWithMode => {
            drafts.set_prompt(&thread, "Saved text".into(), 4).unwrap();
        }
        SavedStashDraft::FullDraft => {
            set_stash_draft_content(&drafts, "before");
        }
        SavedStashDraft::ModeOnly | SavedStashDraft::NeverSaved => {}
    }
    if !matches!(seed, SavedStashDraft::NeverSaved) {
        flush_window_drafts(&mut h, &drafts);
    }
    if matches!(seed, SavedStashDraft::ReopenedTextWithMode) {
        window = stash_runtime(&h);
        h.settle();
    }

    let stash = window.prompt_stash(ComposerTarget::Thread(thread.clone()));
    let drafts = window.composer_drafts();
    h.settle();
    let parked = if matches!(seed, SavedStashDraft::FullDraft) {
        drafts.view(&thread).prompt.to_string()
    } else {
        drafts
            .set_prompt(&thread, "Prompt to stash".into(), 6)
            .unwrap();
        "Prompt to stash".into()
    };
    if matches!(edit, StashDraftEdit::ModeBeforeWrite) {
        set_mode(&drafts, RuntimeMode::ApprovalRequired);
    }

    let release = h.platform.fake.defer_transaction();
    let operation = stash.stash_current();
    let (finish, mut result) = futures::channel::oneshot::channel();
    h.spawn(async move { finish.send(operation.await).unwrap() });
    h.settle();
    assert!(result.try_recv().unwrap().is_none());
    let retained_prompt = match edit {
        StashDraftEdit::None | StashDraftEdit::ModeBeforeWrite => String::new(),
        StashDraftEdit::TextDuringWrite => {
            drafts
                .set_prompt(&thread, "Typed during stash".into(), 5)
                .unwrap();
            "Typed during stash".to_owned()
        }
        StashDraftEdit::FullDraftDuringWrite => {
            set_mode(&drafts, RuntimeMode::ApprovalRequired);
            set_stash_draft_content(&drafts, "later")
        }
    };
    let queued_load = matches!(seed, SavedStashDraft::NeverSaved).then(|| {
        let drafts = drafts.clone();
        let (finish, mut result) = futures::channel::oneshot::channel();
        h.spawn(async move { finish.send(drafts.load().await).unwrap() });
        h.settle();
        assert!(
            result.try_recv().unwrap().is_none(),
            "load waits for the stash writer"
        );
        result
    });

    h.platform.fake.fail_next_read("current");
    release.send(()).unwrap();
    h.settle();
    let completion = result
        .try_recv()
        .unwrap()
        .expect("stash completed")
        .unwrap();
    if let Some(mut result) = queued_load {
        result
            .try_recv()
            .unwrap()
            .expect("queued load completed")
            .unwrap();
    }
    assert!(completion.notices.iter().any(|notice| {
        notice.title == "Prompt stashed, but the composer draft could not be saved"
    }));
    assert_eq!(stash.snapshot().entries[0].prompt, parked);
    let committed = saved_window_draft(&h, "env:a");
    if keeps_mode {
        let committed = committed.unwrap();
        assert_eq!(committed["prompt"], "");
        assert_eq!(committed["runtimeMode"], "full-access");
        assert_eq!(committed["cursor"], 0);
        assert_eq!(committed["attachments"], json!([]));
        for field in ["files", "threadContexts"] {
            assert!(
                committed[field].as_array().is_none_or(Vec::is_empty),
                "{field}"
            );
        }
        assert!(committed["replyTo"].is_null());
    } else {
        assert!(committed.is_none(), "cleanup leaves no saved row");
    }

    let other = stash_runtime(&h);
    h.settle();
    let other_drafts = other.composer_drafts();
    other_drafts
        .set_prompt(&thread, "Other window".into(), 4)
        .unwrap();
    flush_window_drafts(&mut h, &other_drafts);
    assert_eq!(
        saved_window_draft(&h, "env:a").unwrap()["prompt"],
        "Other window"
    );
    h.platform
        .fake
        .emit(t3_client::platform::PlatformEvent::StorageChanged(
            storage_key(DraftFormat::Web),
        ));
    h.settle();
    let live = drafts.view(&thread);
    h.advance(500);
    let saved = saved_window_draft(&h, "env:a");
    let expected = match edit {
        StashDraftEdit::None => "Other window",
        _ => &retained_prompt,
    };
    let saved_prompt = saved.as_ref().and_then(|draft| draft["prompt"].as_str());
    assert_eq!(
        (&*live.prompt, saved_prompt),
        (expected, Some(expected)),
        "{seed:?}, {edit:?}"
    );
    let saved = saved.unwrap();
    match edit {
        StashDraftEdit::None => assert_eq!(live.cursor, 4),
        StashDraftEdit::TextDuringWrite => assert_eq!(saved["cursor"], 5),
        StashDraftEdit::ModeBeforeWrite => assert_eq!(saved["runtimeMode"], "approval-required"),
        StashDraftEdit::FullDraftDuringWrite => {
            assert_eq!(saved["cursor"], 2);
            assert_eq!(saved["attachments"][0]["id"], "later");
            assert_eq!(saved["files"][0]["id"], "later");
            assert_eq!(saved["threadContexts"][0]["contextId"], "thread_later");
            assert_eq!(saved["replyTo"]["contextId"], "response_later");
            assert_eq!(saved["runtimeMode"], "approval-required");
            assert_eq!(saved["interactionMode"], "plan");
        }
    }
}

#[test]
fn a_failed_stash_flush_keeps_a_remote_edit_to_a_mode_only_draft() {
    check_remote_draft_after_failed_stash_flush(SavedStashDraft::ModeOnly, StashDraftEdit::None);
}

#[test]
fn a_failed_stash_flush_keeps_a_remote_edit_to_a_reopened_draft() {
    check_remote_draft_after_failed_stash_flush(
        SavedStashDraft::ReopenedTextWithMode,
        StashDraftEdit::None,
    );
}

#[test]
fn a_failed_stash_flush_keeps_a_remote_draft_when_cleanup_removed_the_saved_row() {
    check_remote_draft_after_failed_stash_flush(SavedStashDraft::TextOnly, StashDraftEdit::None);
}

#[test]
fn a_queued_reload_after_a_failed_stash_flush_keeps_a_later_save_for_a_never_saved_draft() {
    check_remote_draft_after_failed_stash_flush(SavedStashDraft::NeverSaved, StashDraftEdit::None);
}

#[test]
fn a_failed_stash_flush_keeps_text_typed_during_the_write() {
    check_remote_draft_after_failed_stash_flush(
        SavedStashDraft::ReopenedTextWithMode,
        StashDraftEdit::TextDuringWrite,
    );
}

#[test]
fn a_failed_stash_flush_keeps_a_remote_edit_after_stashing_a_full_draft() {
    check_remote_draft_after_failed_stash_flush(SavedStashDraft::FullDraft, StashDraftEdit::None);
}

#[test]
fn a_failed_stash_flush_keeps_a_session_image_added_during_the_write() {
    use t3_client::thread_views::composer::{target::ComposerTarget, web_content, web_models};
    use t3_contracts::provider_policy::{ProviderInteractionMode, RuntimeMode};

    let mut h = Harness::new("env");
    let window = stash_runtime(&h);
    let thread = window_thread("a");
    let stash = window.prompt_stash(ComposerTarget::Thread(thread.clone()));
    let drafts = window.composer_drafts();
    h.settle();
    drafts.set_prompt(&thread, "Park this".into(), 0).unwrap();
    drafts
        .update(|document| {
            web_models::set_runtime_mode(document, "env:a", Some(RuntimeMode::FullAccess));
            Ok(())
        })
        .unwrap();
    flush_window_drafts(&mut h, &drafts);

    let release = h.platform.fake.defer_transaction();
    let operation = stash.stash_current();
    let (finish, mut result) = futures::channel::oneshot::channel();
    h.spawn(async move { finish.send(operation.await).unwrap() });
    h.settle();
    assert!(result.try_recv().unwrap().is_none());
    drafts
        .update(|document| {
            let image = json!({
                "id": "late", "type": "image", "name": "late.gif", "mimeType": "image/gif",
                "sizeBytes": 1, "fileUri": "late", "previewUrl": "blob:late"
            });
            web_content::add_images(document, "env:a", &[image], false);
            Ok(())
        })
        .unwrap();
    h.platform
        .fake
        .push_host(Err(t3_client::platform::PlatformError::Unsupported(
            "Image bytes unavailable".into(),
        )));
    h.platform.fake.fail_next_read("current");
    release.send(()).unwrap();
    h.settle();
    let completion = result
        .try_recv()
        .unwrap()
        .expect("stash completed")
        .unwrap();
    assert!(completion.notices.iter().any(|notice| {
        notice.title == "Prompt stashed, but the composer draft could not be saved"
    }));
    assert!(stash.snapshot().entries[0].attachments.is_empty());
    assert_eq!(
        saved_window_draft(&h, "env:a").unwrap()["attachments"],
        json!([])
    );

    let other = stash_runtime(&h);
    h.settle();
    let other_drafts = other.composer_drafts();
    other_drafts
        .update(|document| {
            web_models::set_interaction_mode(
                document,
                "env:a",
                Some(ProviderInteractionMode::Plan),
            );
            Ok(())
        })
        .unwrap();
    flush_window_drafts(&mut h, &other_drafts);
    assert_eq!(
        saved_window_draft(&h, "env:a").unwrap()["interactionMode"],
        "plan"
    );
    h.platform
        .fake
        .emit(t3_client::platform::PlatformEvent::StorageChanged(
            storage_key(DraftFormat::Web),
        ));
    h.settle();

    // The image's live preview is available even though there are no bytes to persist.
    assert_eq!(
        drafts.document().borrow()["draftsByThreadKey"]["env:a"]["images"][0]["id"],
        "late"
    );
}

#[test]
fn a_failed_stash_flush_keeps_draft_fields_edited_during_the_write() {
    check_remote_draft_after_failed_stash_flush(
        SavedStashDraft::FullDraft,
        StashDraftEdit::FullDraftDuringWrite,
    );
}

#[test]
fn a_failed_stash_flush_keeps_an_unsaved_mode_change_made_before_the_write() {
    check_remote_draft_after_failed_stash_flush(
        SavedStashDraft::ModeOnly,
        StashDraftEdit::ModeBeforeWrite,
    );
}

#[test]
fn a_stash_retry_preserves_a_newer_saved_draft_for_another_thread() {
    use t3_client::thread_views::composer::target::ComposerTarget;
    let mut h = Harness::new("env");
    let first = stash_runtime(&h);
    let target = window_thread("a");
    let other_thread = window_thread("b");
    let stash = first.prompt_stash(ComposerTarget::Thread(target.clone()));
    h.settle();
    seed_window_draft(&first, "a");
    seed_window_draft(&first, "b");
    let drafts = first.composer_drafts();
    flush_window_drafts(&mut h, &drafts);
    let second = stash_runtime(&h);
    h.settle();
    let second_drafts = second.composer_drafts();

    let release_first = h.platform.fake.defer_transaction();
    let operation = stash.stash_current();
    let (finish, mut result) = futures::channel::oneshot::channel();
    h.spawn(async move {
        finish.send(operation.await).unwrap();
    });
    h.settle();
    assert!(result.try_recv().unwrap().is_none());
    second_drafts
        .set_prompt(&other_thread, "Remote B while held".into(), 0)
        .unwrap();
    flush_window_drafts(&mut h, &second_drafts);
    assert_eq!(
        saved_window_draft(&h, "env:b").unwrap()["prompt"],
        "Remote B while held"
    );
    let release_retry = h.platform.fake.defer_transaction();
    release_first.send(()).unwrap();
    h.settle();
    assert!(
        result.try_recv().unwrap().is_none(),
        "retry transaction is held"
    );
    assert_eq!(
        saved_window_draft(&h, "env:a").unwrap()["prompt"],
        "Window a"
    );
    assert!(stash.snapshot().entries.is_empty());
    release_retry.send(()).unwrap();
    h.settle();
    result
        .try_recv()
        .unwrap()
        .expect("retry completed")
        .unwrap();
    let reloaded = stash_runtime(&h);
    h.settle();
    let reopened = reloaded.composer_drafts();
    assert_eq!(stash.snapshot().entries.len(), 1);
    assert_eq!(stash.snapshot().entries[0].prompt, "Window a");
    assert_eq!(stash_image_keys(&h).len(), 1);
    for service in [&drafts, &reopened] {
        assert_eq!(&*service.view(&target).prompt, "");
        assert_eq!(&*service.view(&other_thread).prompt, "Remote B while held");
    }
}

fn check_stash_retry_keeps_the_first_saved_row(debounce: bool) {
    use t3_client::thread_views::composer::{stash_service, target::ComposerTarget};

    let mut h = Harness::new("env");
    let held_read = Rc::new(std::cell::RefCell::new(None));
    let local = t3_client::composition::ClientRuntime::new(
        RefusingWrites {
            inner: h.platform.clone(),
            namespace: Default::default(),
            held_read: held_read.clone(),
            held_yield: Default::default(),
        },
        t3_client::ClientStore::default(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        h.spawner(),
    );
    let thread = window_thread("a");
    let stash = local.prompt_stash(ComposerTarget::Thread(thread.clone()));
    let drafts = local.composer_drafts();
    h.settle();
    drafts
        .set_prompt(&thread, "Previously saved".into(), 0)
        .unwrap();
    let flush = drafts.clone();
    h.run(async move { flush.flush().await }).unwrap();
    let other = stash_runtime(&h);
    h.settle();
    let other_drafts = other.composer_drafts();
    drafts
        .set_prompt(&thread, "My unsaved draft".into(), 0)
        .unwrap();

    let release = h.platform.fake.defer_transaction();
    let operation = stash.stash_current();
    let (finish, mut result) = futures::channel::oneshot::channel();
    h.spawn(async move {
        finish.send(operation.await).unwrap();
    });
    h.settle();
    assert!(result.try_recv().unwrap().is_none());
    other_drafts
        .set_prompt(&thread, "New remote draft".into(), 0)
        .unwrap();
    flush_window_drafts(&mut h, &other_drafts);

    let (release_retry, wait) = futures::channel::oneshot::channel();
    held_read.replace(Some((stash_service::storage_key(), wait)));
    release.send(()).unwrap();
    h.settle();
    assert!(
        held_read.borrow().is_none(),
        "retry is waiting for the stash read"
    );
    assert!(result.try_recv().unwrap().is_none());
    let expected = if debounce {
        h.advance(500);
        "My unsaved draft"
    } else {
        let load = drafts.clone();
        h.run(async move { load.load().await }).unwrap();
        "New remote draft"
    };
    assert_eq!(&*drafts.view(&thread).prompt, "My unsaved draft");
    assert_eq!(saved_window_draft(&h, "env:a").unwrap()["prompt"], expected);

    release_retry.send(()).unwrap();
    h.settle();
    let outcome = result.try_recv().unwrap().expect("operation completed");
    assert!(
        matches!(outcome, Err(t3_client::ClientError::Cancelled)),
        "{outcome:?}"
    );
    assert!(stash.snapshot().entries.is_empty());
    assert!(stash_image_keys(&h).is_empty());
    assert_eq!(&*drafts.view(&thread).prompt, "My unsaved draft");
    assert_eq!(saved_window_draft(&h, "env:a").unwrap()["prompt"], expected);
}

#[test]
fn a_stash_retry_cancels_after_a_reload_of_a_newer_same_thread_draft() {
    check_stash_retry_keeps_the_first_saved_row(false);
}

#[test]
fn a_stash_retry_keeps_its_first_saved_row_even_after_its_own_debounce() {
    check_stash_retry_keeps_the_first_saved_row(true);
}

#[derive(Clone, Copy, Debug)]
enum DraftSavedWhileWaiting {
    OtherWindow,
    OtherWindowWithMatchingText,
    PassThroughLocalFlush,
    LocalDebounce,
    OlderLocalSnapshot,
    OtherWindowBeforeReadback,
}

fn check_draft_saved_while_waiting_for_stash_gate(save: DraftSavedWhileWaiting) {
    use t3_client::thread_views::composer::{target::ComposerTarget, web_drafts};

    let mut h = Harness::new("env");
    let held_read = Rc::new(std::cell::RefCell::new(None));
    let window = t3_client::composition::ClientRuntime::new(
        RefusingWrites {
            inner: h.platform.clone(),
            namespace: Default::default(),
            held_read: held_read.clone(),
            held_yield: Default::default(),
        },
        t3_client::ClientStore::default(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        h.spawner(),
    );
    let thread = window_thread("a");
    let stash = window.prompt_stash(ComposerTarget::Thread(thread.clone()));
    let drafts = window.composer_drafts();
    h.settle();
    drafts.set_prompt(&thread, "Old entry".into(), 0).unwrap();
    h.run(stash.stash_current()).unwrap();
    let old_entry = stash.snapshot().entries[0].id.clone();
    drafts
        .set_prompt(&thread, "Previously saved".into(), 0)
        .unwrap();
    flush_window_drafts(&mut h, &drafts);
    let other = stash_runtime(&h);
    h.settle();
    let other_drafts = other.composer_drafts();
    let old_saved = saved_window_draft(&h, "env:a").unwrap();
    drafts
        .update(|document| {
            document["draftsByThreadKey"]["env:a"] = web_drafts::hydrate_draft(&old_saved);
            Ok(())
        })
        .unwrap();
    let earlier_save = matches!(
        save,
        DraftSavedWhileWaiting::OlderLocalSnapshot
            | DraftSavedWhileWaiting::OtherWindowBeforeReadback
    )
    .then(|| {
        drafts
            .set_prompt(&thread, "Earlier local edit".into(), 3)
            .unwrap();
        let release = h.platform.fake.defer_transaction();
        let drafts = drafts.clone();
        h.spawn(async move {
            drafts.flush().await.unwrap();
        });
        h.settle();
        assert_eq!(saved_window_draft(&h, "env:a").unwrap(), old_saved);
        release
    });
    drafts
        .set_prompt(&thread, "My unsaved draft".into(), 3)
        .unwrap();
    let revision = drafts.view(&thread).revision;
    let captured = drafts.document().borrow()["draftsByThreadKey"]["env:a"].clone();

    let release_delete = h.platform.fake.defer_transaction();
    let delete = stash.delete(old_entry);
    h.spawn(async move {
        delete.await.unwrap();
    });
    h.settle();
    let (finish, mut result) = futures::channel::oneshot::channel();
    let operation = stash.stash_current();
    h.spawn(async move { finish.send(operation.await).unwrap() });
    h.settle();
    assert!(
        result.try_recv().unwrap().is_none(),
        "stash waits for the gate"
    );

    let saved = match save {
        DraftSavedWhileWaiting::OtherWindow
        | DraftSavedWhileWaiting::OtherWindowWithMatchingText
        | DraftSavedWhileWaiting::PassThroughLocalFlush => {
            let prompt = if matches!(save, DraftSavedWhileWaiting::OtherWindow) {
                "New remote draft"
            } else {
                "My unsaved draft"
            };
            other_drafts.set_prompt(&thread, prompt.into(), 3).unwrap();
            flush_window_drafts(&mut h, &other_drafts);
            h.platform
                .fake
                .emit(t3_client::platform::PlatformEvent::StorageChanged(
                    storage_key(DraftFormat::Web),
                ));
            h.settle();
            if !matches!(save, DraftSavedWhileWaiting::OtherWindow) {
                assert_eq!(
                    captured,
                    web_drafts::hydrate_draft(&saved_window_draft(&h, "env:a").unwrap())
                );
            }
            if matches!(save, DraftSavedWhileWaiting::PassThroughLocalFlush) {
                let drafts = drafts.clone();
                assert!(h.run(async move { drafts.flush().await }).unwrap());
            }
            prompt
        }
        DraftSavedWhileWaiting::LocalDebounce => {
            h.advance(500);
            "My unsaved draft"
        }
        DraftSavedWhileWaiting::OlderLocalSnapshot => {
            earlier_save.unwrap().send(()).unwrap();
            h.settle();
            "Earlier local edit"
        }
        DraftSavedWhileWaiting::OtherWindowBeforeReadback => {
            let (release_read, read) = futures::channel::oneshot::channel();
            held_read.replace(Some((storage_key(DraftFormat::Web), read)));
            earlier_save.unwrap().send(()).unwrap();
            h.settle();
            assert!(
                held_read.borrow().is_none(),
                "the local flush reached readback"
            );
            assert_eq!(
                saved_window_draft(&h, "env:a").unwrap()["prompt"],
                "Earlier local edit"
            );
            other_drafts
                .set_prompt(&thread, "My unsaved draft".into(), 3)
                .unwrap();
            flush_window_drafts(&mut h, &other_drafts);
            assert_eq!(
                captured,
                web_drafts::hydrate_draft(&saved_window_draft(&h, "env:a").unwrap())
            );
            release_read.send(()).unwrap();
            h.settle();
            "My unsaved draft"
        }
    };
    assert_eq!(saved_window_draft(&h, "env:a").unwrap()["prompt"], saved);
    assert_eq!(&*drafts.view(&thread).prompt, "My unsaved draft");
    assert_eq!(drafts.view(&thread).revision, revision, "{save:?}");
    release_delete.send(()).unwrap();
    h.settle();
    let outcome = result.try_recv().unwrap().expect("stash completed");
    if matches!(save, DraftSavedWhileWaiting::LocalDebounce) {
        outcome.unwrap();
        assert_eq!(&*stash.snapshot().entries[0].prompt, "My unsaved draft");
        assert!(saved_window_draft(&h, "env:a").is_none());
        assert_eq!(&*drafts.view(&thread).prompt, "");
    } else {
        assert!(
            matches!(outcome, Err(t3_client::ClientError::Cancelled)),
            "{save:?}: {outcome:?}"
        );
        assert!(stash.snapshot().entries.is_empty());
        assert_eq!(saved_window_draft(&h, "env:a").unwrap()["prompt"], saved);
        assert_eq!(&*drafts.view(&thread).prompt, "My unsaved draft");
    }
}

#[test]
fn a_stash_waiting_for_the_gate_cancels_after_reloading_a_newer_same_thread_draft() {
    check_draft_saved_while_waiting_for_stash_gate(DraftSavedWhileWaiting::OtherWindow);
}

#[test]
fn reloading_a_remote_save_that_matches_the_capture_still_cancels_the_stash() {
    check_draft_saved_while_waiting_for_stash_gate(
        DraftSavedWhileWaiting::OtherWindowWithMatchingText,
    );
}

#[test]
fn a_flush_that_carries_a_remote_draft_forward_does_not_authorize_stashing_it() {
    check_draft_saved_while_waiting_for_stash_gate(DraftSavedWhileWaiting::PassThroughLocalFlush);
}

#[test]
fn a_stash_waiting_for_the_gate_can_clear_its_own_debounced_save() {
    check_draft_saved_while_waiting_for_stash_gate(DraftSavedWhileWaiting::LocalDebounce);
}

#[test]
fn a_stash_waiting_for_the_gate_cancels_after_an_older_local_snapshot_is_saved() {
    check_draft_saved_while_waiting_for_stash_gate(DraftSavedWhileWaiting::OlderLocalSnapshot);
}

#[test]
fn a_remote_save_read_back_after_a_local_flush_does_not_authorize_stashing_it() {
    check_draft_saved_while_waiting_for_stash_gate(
        DraftSavedWhileWaiting::OtherWindowBeforeReadback,
    );
}

#[test]
fn a_stash_encoding_images_cancels_after_reloading_a_newer_same_thread_draft() {
    use t3_client::thread_views::composer::{target::ComposerTarget, web_content};

    for remote_save in [false, true] {
        let mut h = Harness::new("env");
        let thread = window_thread("a");
        let other = stash_runtime(&h);
        let other_drafts = other.composer_drafts();
        h.settle();
        other_drafts
            .set_prompt(&thread, "Previously saved".into(), 0)
            .unwrap();
        let mut png = noise_png(1, 1);
        png.resize(1_000_000, 0);
        let mut image = draft_image("large", "large.png", png_data_url(&png));
        image["mimeType"] = json!("image/png");
        other_drafts
            .update(|document| {
                web_content::add_images(document, "env:a", &[image], false);
                Ok(())
            })
            .unwrap();
        flush_window_drafts(&mut h, &other_drafts);

        let held_yield = Rc::new(std::cell::RefCell::new(None));
        let window = t3_client::composition::ClientRuntime::new(
            RefusingWrites {
                inner: h.platform.clone(),
                namespace: Default::default(),
                held_read: Default::default(),
                held_yield: held_yield.clone(),
            },
            t3_client::ClientStore::default(),
            t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
            h.spawner(),
        );
        let drafts = window.composer_drafts();
        let stash = window.prompt_stash(ComposerTarget::Thread(thread.clone()));
        h.settle();
        assert!(stash.snapshot().can_stash);
        h.settle();
        drafts
            .set_prompt(&thread, "My unsaved draft".into(), 3)
            .unwrap();
        h.settle();
        let revision = drafts.view(&thread).revision;
        let (release_encoding, encoding) = futures::channel::oneshot::channel();
        *held_yield.borrow_mut() = Some(encoding);
        let (finish, mut result) = futures::channel::oneshot::channel();
        let operation = stash.stash_current();
        h.spawn(async move { finish.send(operation.await).unwrap() });
        h.settle();
        assert!(
            held_yield.borrow().is_none(),
            "stash reached its encoding yield"
        );
        assert!(result.try_recv().unwrap().is_none());

        if remote_save {
            other_drafts
                .set_prompt(&thread, "New remote draft".into(), 4)
                .unwrap();
            flush_window_drafts(&mut h, &other_drafts);
            let load = drafts.clone();
            h.run(async move { load.load().await }).unwrap();
        }
        assert_eq!(drafts.view(&thread).revision, revision);
        assert_eq!(&*drafts.view(&thread).prompt, "My unsaved draft");
        release_encoding.send(()).unwrap();
        h.settle();
        let outcome = result.try_recv().unwrap().expect("stash completed");
        if remote_save {
            assert!(
                matches!(outcome, Err(t3_client::ClientError::Cancelled)),
                "{outcome:?}"
            );
            assert!(stash.snapshot().entries.is_empty());
            assert!(stash_image_keys(&h).is_empty());
            assert_eq!(
                saved_window_draft(&h, "env:a").unwrap()["prompt"],
                "New remote draft"
            );
            assert_eq!(&*drafts.view(&thread).prompt, "My unsaved draft");
        } else {
            outcome.unwrap();
            assert_eq!(stash.snapshot().entries[0].prompt, "My unsaved draft");
            assert_eq!(stash_image_keys(&h).len(), 1);
            assert!(saved_window_draft(&h, "env:a").is_none());
        }
    }
}

fn seed_new_thread_stash_draft<P: t3_client::platform::Platform + 'static>(
    drafts: &ComposerDraftService<P>,
    id: &str,
    prompt: &str,
) {
    drafts
        .update(|document| {
            document["draftThreadsByThreadKey"][id] = json!({
                "threadId": "reserved", "environmentId": "env", "projectId": "project",
                "createdAt": "2025-01-01T00:00:00.000Z"
            });
            Ok(())
        })
        .unwrap();
    drafts
        .set_prompt_key(id, prompt.into(), prompt.len())
        .unwrap();
}

#[test]
fn new_thread_stash_round_trips_an_unlinked_draft_through_the_shared_stash() {
    use t3_client::thread_views::composer::{target::ComposerTarget, web_content};

    let mut h = Harness::new("env");
    let runtime = stash_runtime(&h);
    let id = "unlinked-draft";
    let target = ComposerTarget::Draft {
        draft_id: id.into(),
        environment_id: None,
    };
    let stash = runtime.prompt_stash(target.clone());
    let thread_stash = runtime.prompt_stash(ComposerTarget::Thread(key()));
    h.settle();
    let drafts = runtime.composer_drafts();
    drafts
        .set_prompt_key(id, "Unlinked prompt".into(), 15)
        .unwrap();
    drafts
        .update(|document| {
            web_content::add_images(
                document,
                id,
                &[draft_image("draft-image", "draft.gif", STASH_GIF.into())],
                false,
            );
            Ok(())
        })
        .unwrap();
    flush_window_drafts(&mut h, &drafts);
    drafts
        .set_prompt(&key(), "Thread prompt".into(), 13)
        .unwrap();
    flush_window_drafts(&mut h, &drafts);

    h.run(stash.stash_current()).unwrap();
    let entry = thread_stash.snapshot().entries[0].clone();
    assert_eq!(entry.prompt, "Unlinked prompt");
    assert_eq!(entry.attachments[0].name, "draft.gif");
    assert!(saved_window_draft(&h, id).is_none());
    assert_eq!(
        saved_window_draft(&h, "env:thread").unwrap()["prompt"],
        "Thread prompt"
    );

    let reopened = stash_runtime(&h);
    let reopened_stash = reopened.prompt_stash(target);
    h.settle();
    h.run(reopened_stash.restore(entry.id.clone()).unwrap())
        .unwrap();
    assert!(reopened_stash.snapshot().entries.is_empty());
    let restored = saved_window_draft(&h, id).unwrap();
    assert_eq!(restored["prompt"], "Unlinked prompt");
    assert_eq!(restored["attachments"][0]["dataUrl"], STASH_GIF);
}

#[test]
fn new_thread_stash_keeps_an_unmapped_session_available_for_restore() {
    for saved_before_stash in [true, false] {
        check_new_thread_stash_session(saved_before_stash);
    }
}

fn check_new_thread_stash_session(saved_before_stash: bool) {
    use t3_client::navigation::new_thread::{NewThreadView, Target};

    let mut h = Harness::new("env");
    let runtime = stash_runtime(&h);
    let id = "unmapped-draft";
    let navigation = runtime.new_threads();
    let stash = navigation.prompt_stash(id);
    h.settle();
    let drafts = runtime.composer_drafts();
    seed_new_thread_stash_draft(&drafts, id, "Keep the route");
    drafts
        .update(|document| {
            t3_client::thread_views::composer::web_models::set_runtime_mode(
                document,
                id,
                Some(t3_contracts::provider_policy::RuntimeMode::FullAccess),
            );
            Ok(())
        })
        .unwrap();
    if saved_before_stash {
        flush_window_drafts(&mut h, &drafts);
    }
    let mut route = navigation.watch(Target::Draft(id.into()));
    let (initial, route) = h.run(async move { (route.next().await.unwrap(), route) });
    assert!(matches!(initial.as_ref(), NewThreadView::Draft(_)));

    let other = stash_runtime(&h);
    let other_navigation = other.new_threads();
    let other_stash = other_navigation.prompt_stash(id);
    let mut stash_changes = other_stash.changes();
    h.spawn(async move { while stash_changes.next().await.is_some() {} });
    let other_drafts = other.composer_drafts();
    let mut other_route = other_navigation.watch(Target::Draft(id.into()));
    let (initial, other_route) =
        h.run(async move { (other_route.next().await.unwrap(), other_route) });
    assert_eq!(
        matches!(initial.as_ref(), NewThreadView::Draft(_)),
        saved_before_stash
    );

    h.run(stash.stash_current()).unwrap();
    assert!(drafts.view_key(id).prompt.is_empty());
    assert_eq!(navigation.draft_key(id).unwrap().thread.0, "reserved");
    assert!(saved_window_session(&h, id).is_none());

    h.platform
        .fake
        .emit(t3_client::platform::PlatformEvent::StorageChanged(
            storage_key(DraftFormat::Web),
        ));
    h.platform
        .fake
        .emit(t3_client::platform::PlatformEvent::StorageChanged(
            t3_client::thread_views::composer::stash_service::storage_key(),
        ));
    h.settle();
    assert!(navigation.draft_key(id).is_some());
    if saved_before_stash {
        assert!(other_navigation.draft_key(id).is_some());
        assert!(other_drafts.view_key(id).prompt.is_empty());
    } else {
        assert!(
            other_drafts.document().borrow()["draftThreadsByThreadKey"]
                .get(id)
                .is_none()
        );
    }

    other_drafts
        .set_prompt(&key(), "Other window".into(), 12)
        .unwrap();
    flush_window_drafts(&mut h, &other_drafts);
    let reload = drafts.clone();
    h.run(async move { reload.load().await }).unwrap();
    assert!(navigation.draft_key(id).is_some());
    assert_eq!(drafts.view(&key()).prompt.as_ref(), "Other window");
    assert_eq!(
        drafts.document().borrow()["draftsByThreadKey"][id]["runtimeMode"],
        "full-access"
    );
    assert!(saved_window_session(&h, id).is_none());

    let entry = stash.snapshot().entries[0].clone();
    if saved_before_stash {
        h.run(other_stash.restore(entry.id.clone()).unwrap())
            .unwrap();
        let reload = drafts.clone();
        h.run(async move { reload.load().await }).unwrap();
    } else {
        h.run(stash.restore(entry.id.clone()).unwrap()).unwrap();
    }
    assert_eq!(drafts.view_key(id).prompt.as_ref(), "Keep the route");
    assert_eq!(
        saved_window_draft(&h, id).unwrap()["prompt"],
        "Keep the route"
    );
    assert!(saved_window_session(&h, id).is_some());

    drop(route);
    drop(other_route);
    drafts.set_prompt_key(id, String::new(), 0).unwrap();
    flush_window_drafts(&mut h, &drafts);
    assert!(
        navigation.draft_key(id).is_none(),
        "ordinary clearing can prune the closed route"
    );
}

fn saved_window_session(h: &Harness, id: &str) -> Option<serde_json::Value> {
    saved_window_document(h)?.state()["draftThreadsByThreadKey"]
        .get(id)
        .cloned()
}

#[test]
fn new_thread_stash_keeps_text_reachable_when_a_second_window_saves_before_reload() {
    use t3_client::navigation::new_thread::{NewThreadView, Target};

    let mut h = Harness::new("env");
    let id = "unmapped-draft";
    let first = stash_runtime(&h);
    let first_navigation = first.new_threads();
    let stash = first_navigation.prompt_stash(id);
    h.settle();
    let first_drafts = first.composer_drafts();
    seed_new_thread_stash_draft(&first_drafts, id, "Shared draft");
    flush_window_drafts(&mut h, &first_drafts);
    let second = stash_runtime(&h);
    let second_navigation = second.new_threads();
    h.settle();
    let second_drafts = second.composer_drafts();
    let mut first_route = first_navigation.watch(Target::Draft(id.into()));
    let mut second_route = second_navigation.watch(Target::Draft(id.into()));
    let (_first_route, _second_route) = h.run(async move {
        for route in [&mut first_route, &mut second_route] {
            assert!(matches!(
                route.next().await.unwrap().as_ref(),
                NewThreadView::Draft(_)
            ));
        }
        (first_route, second_route)
    });

    let release_stash = h.platform.fake.defer_transaction();
    let operation = stash.stash_current();
    let (finish, mut result) = futures::channel::oneshot::channel();
    h.spawn(async move { finish.send(operation.await).unwrap() });
    h.settle();
    let release_followup = h.platform.fake.defer_transaction();
    release_stash.send(()).unwrap();
    h.settle();
    assert!(saved_window_session(&h, id).is_some());
    let reload = second_drafts.clone();
    h.run(async move { reload.load().await }).unwrap();
    assert!(second_drafts.view_key(id).prompt.is_empty());
    release_followup.send(()).unwrap();
    h.settle();
    result.try_recv().unwrap().unwrap().unwrap();
    assert!(saved_window_session(&h, id).is_none());

    // Save using the baseline from between the two writes, before delivering the next event.
    second_drafts
        .set_prompt_key(id, "B typed".into(), 7)
        .unwrap();
    flush_window_drafts(&mut h, &second_drafts);
    assert_eq!(saved_window_draft(&h, id).unwrap()["prompt"], "B typed");
    assert!(
        saved_window_session(&h, id).is_some(),
        "the text needs its draft session"
    );
    let reload = second_drafts.clone();
    h.run(async move { reload.load().await }).unwrap();
    second_drafts
        .set_prompt_key(id, "B typed more".into(), 12)
        .unwrap();
    flush_window_drafts(&mut h, &second_drafts);
    let restarted = stash_runtime(&h);
    h.settle();
    assert_eq!(
        restarted.new_threads().draft_key(id).unwrap().thread.0,
        "reserved"
    );
    assert_eq!(
        &*restarted.composer_drafts().view_key(id).prompt,
        "B typed more"
    );
}

#[test]
fn editing_an_orphaned_draft_repairs_its_session_while_the_route_is_still_open() {
    use t3_client::navigation::new_thread::Target;

    let mut h = Harness::new("env");
    let runtime = stash_runtime(&h);
    let id = "unmapped-draft";
    let navigation = runtime.new_threads();
    h.settle();
    let drafts = runtime.composer_drafts();
    seed_new_thread_stash_draft(&drafts, id, "Original text");
    flush_window_drafts(&mut h, &drafts);
    let mut route = navigation.watch(Target::Draft(id.into()));
    let (_, _route) = h.run(async move { (route.next().await.unwrap(), route) });

    // An earlier client saved the composer row without its session.
    let platform = h.platform.clone();
    h.run(async move {
        let key = storage_key(DraftFormat::Web);
        let bytes = platform
            .get(StorageArea::Ordinary, key.clone())
            .await
            .unwrap()
            .unwrap();
        let document = SavedDraftDocument::decode_web(&bytes).unwrap();
        let mut state = document.state().clone();
        state["draftThreadsByThreadKey"] = json!({});
        let orphaned = document.replace_current_web_state(state).unwrap();
        platform
            .write(
                StorageArea::Ordinary,
                vec![StorageWrite {
                    key,
                    value: Some(orphaned.encode().unwrap()),
                }],
            )
            .await
            .unwrap();
    });
    let reload = drafts.clone();
    h.run(async move { reload.load().await }).unwrap();
    assert_eq!(&*drafts.view_key(id).prompt, "Original text");
    assert!(navigation.draft_key(id).is_some());
    drafts.set_prompt_key(id, "Edited text".into(), 11).unwrap();
    flush_window_drafts(&mut h, &drafts);
    assert_eq!(saved_window_draft(&h, id).unwrap()["prompt"], "Edited text");
    assert!(saved_window_session(&h, id).is_some());
}

#[test]
fn new_thread_stash_keeps_an_empty_route_available_after_leaving_and_saving() {
    use t3_client::navigation::new_thread::{NewThreadView, Target};

    let mut h = Harness::new("env");
    let runtime = stash_runtime(&h);
    let id = "unmapped-draft";
    let navigation = runtime.new_threads();
    let stash = navigation.prompt_stash(id);
    h.settle();
    let drafts = runtime.composer_drafts();
    seed_new_thread_stash_draft(&drafts, id, "Stash this prompt");
    flush_window_drafts(&mut h, &drafts);
    let mut route = navigation.watch(Target::Draft(id.into()));
    let route = h.run(async move {
        assert!(matches!(
            route.next().await.unwrap().as_ref(),
            NewThreadView::Draft(_)
        ));
        route
    });
    h.run(stash.stash_current()).unwrap();
    assert!(saved_window_session(&h, id).is_none());
    drop(route);

    seed_new_thread_stash_draft(&drafts, "never-mounted", "");
    drafts.set_prompt(&key(), "Unrelated".into(), 9).unwrap();
    flush_window_drafts(&mut h, &drafts);
    let reload = drafts.clone();
    h.run(async move { reload.load().await }).unwrap();
    assert!(navigation.draft_key("never-mounted").is_none());
    let mut route = navigation.watch(Target::Draft(id.into()));
    assert!(matches!(
        h.run(async move { route.next().await.unwrap() }).as_ref(),
        NewThreadView::Draft(_)
    ));
    assert!(drafts.view_key(id).prompt.is_empty());
    assert!(saved_window_session(&h, id).is_none());
    let restarted = stash_runtime(&h);
    h.settle();
    assert!(restarted.new_threads().draft_key(id).is_none());
}

#[test]
fn a_closed_empty_draft_follows_a_promotion_saved_first_by_another_window() {
    use t3_client::navigation::new_thread::{Destination, NewThreadView, Target};
    use t3_client::thread_views::composer::web_drafts;

    let mut h = Harness::new("env");
    let window = stash_runtime(&h);
    let id = "y";
    let target = Target::Draft(id.into());
    let navigation = window.new_threads();
    let stash = navigation.prompt_stash(id);
    h.settle();
    let drafts = window.composer_drafts();
    seed_new_thread_stash_draft(&drafts, id, "Stash this prompt");
    flush_window_drafts(&mut h, &drafts);

    let other = stash_runtime(&h);
    let other_drafts = other.composer_drafts();
    let mut route = navigation.watch(target.clone());
    let mut other_route = other.new_threads().watch(target.clone());
    let (route, _other_route) = h.run(async move {
        for route in [&mut route, &mut other_route] {
            assert!(matches!(
                route.next().await.unwrap().as_ref(),
                NewThreadView::Draft(_)
            ));
        }
        (route, other_route)
    });
    h.run(stash.stash_current()).unwrap();
    let reload = other_drafts.clone();
    h.run(async move { reload.load().await }).unwrap();
    assert!(other_drafts.view_key(id).prompt.is_empty());
    drop(route);
    drafts.set_prompt(&key(), "Unrelated".into(), 9).unwrap();
    flush_window_drafts(&mut h, &drafts);
    let promoted = navigation.draft_key(id).expect("closed draft is retained");
    assert!(drafts.view_key(id).prompt.is_empty());
    assert!(saved_window_session(&h, id).is_none());
    assert!(saved_window_draft(&h, id).is_none());

    // Promote before the other window's debounced prompt save runs.
    other_drafts.set_prompt_key(id, "Send".into(), 4).unwrap();
    other_drafts
        .update(|document| {
            assert!(web_drafts::mark_promoting(document, id, None));
            assert!(web_drafts::finalize_promotion(document, id));
            Ok(())
        })
        .unwrap();
    flush_window_drafts(&mut h, &other_drafts);

    let saved = saved_window_document(&h).unwrap();
    assert_eq!(
        saved.state()["promotedDraftRedirects"][id],
        json!({"environmentId": promoted.environment.0, "threadId": promoted.thread.0})
    );
    assert!(saved.state()["draftThreadsByThreadKey"].get(id).is_none());
    let reload = drafts.clone();
    h.run(async move { reload.load().await }).unwrap();
    assert_eq!(
        drafts.document().borrow()["draftThreadsByThreadKey"].get(id),
        None,
        "promotion must drop the retained session from the closed window"
    );

    let store = window.store();
    let session = store.begin_session(promoted.environment.clone());
    let mut shell = fake_server::shell_snapshot(&[&promoted.thread.0]);
    shell["threads"][0]["latestUserMessageAt"] = json!(fake_server::NOW);
    store.update_shell(&promoted.environment, session, |state| {
        state.snapshot = Some(Rc::new(serde_json::from_value(shell).unwrap()));
        true
    });
    assert_eq!(
        h.run(async move { navigation.resolve(&target).await })
            .unwrap(),
        NewThreadView::Navigate(Destination::Thread(promoted))
    );
}

#[test]
fn a_mounted_draft_uses_remote_session_changes_and_promotion() {
    use t3_client::navigation::new_thread::Target;
    use t3_client::thread_views::composer::web_drafts;

    let mut h = Harness::new("env");
    let remote = stash_runtime(&h);
    h.settle();
    let remote_drafts = remote.composer_drafts();
    let id = "unmapped-draft";
    seed_new_thread_stash_draft(&remote_drafts, id, "Promote this");
    flush_window_drafts(&mut h, &remote_drafts);

    let window = stash_runtime(&h);
    let navigation = window.new_threads();
    let mut route = navigation.watch(Target::Draft(id.into()));
    let (_, _route) = h.run(async move { (route.next().await.unwrap(), route) });
    let drafts = window.composer_drafts();

    remote_drafts
        .update(|document| {
            document["draftThreadsByThreadKey"][id]["threadId"] = json!("remote");
            Ok(())
        })
        .unwrap();
    flush_window_drafts(&mut h, &remote_drafts);
    let reload = drafts.clone();
    h.run(async move { reload.load().await }).unwrap();
    assert_eq!(navigation.draft_key(id).unwrap().thread.0, "remote");

    remote_drafts
        .update(|document| {
            assert!(web_drafts::mark_promoting(document, id, None));
            assert!(web_drafts::finalize_promotion(document, id));
            Ok(())
        })
        .unwrap();
    flush_window_drafts(&mut h, &remote_drafts);
    h.run(async move { drafts.load().await }).unwrap();
    assert!(navigation.draft_key(id).is_none());
    assert_eq!(
        saved_window_draft(&h, "env:remote").unwrap()["prompt"],
        "Promote this"
    );
}

#[test]
fn empty_new_thread_sessions_from_stash_are_pruned_after_restart() {
    use t3_client::navigation::new_thread::Target;

    let mut h = Harness::new("env");
    let ids = ["first-draft", "second-draft", "third-draft"];
    for id in ids {
        let runtime = stash_runtime(&h);
        let navigation = runtime.new_threads();
        let stash = navigation.prompt_stash(id);
        h.settle();
        let drafts = runtime.composer_drafts();
        seed_new_thread_stash_draft(&drafts, id, "Stash this prompt");
        let mut route = navigation.watch(Target::Draft(id.into()));
        let (_, route) = h.run(async move { (route.next().await.unwrap(), route) });
        h.run(stash.stash_current()).unwrap();
        let entry = stash.snapshot().entries[0].id.clone();
        h.run(stash.delete(entry)).unwrap();
        drop(route);
    }

    for round in 0..3 {
        let runtime = stash_runtime(&h);
        h.settle();
        let drafts = runtime.composer_drafts();
        drafts
            .set_prompt(&key(), format!("Unrelated {round}"), 0)
            .unwrap();
        flush_window_drafts(&mut h, &drafts);
    }
    let reopened = stash_runtime(&h);
    h.settle();
    for id in ids {
        assert!(
            saved_window_session(&h, id).is_none(),
            "{id} is still on disk"
        );
        assert!(reopened.new_threads().draft_key(id).is_none());
    }
}

#[test]
fn a_fresh_draft_store_cleans_up_legacy_empty_sessions_without_overwriting_remote_edits() {
    let mut h = Harness::new("env");
    let platform = h.platform.clone();
    let key = storage_key(DraftFormat::Web);
    let session = json!({
        "threadId": "reserved", "environmentId": "env", "projectId": "project",
        "createdAt": "2025-01-01T00:00:00.000Z"
    });
    let mut legacy = json!({"version": 9, "state": {
        "draftsByThreadKey": {},
        "draftThreadsByThreadKey": {"closed": session, "edited": session},
        "logicalProjectDraftThreadKeyByLogicalProjectKey": {},
    }});
    let write = |record: &serde_json::Value| {
        let bytes = serde_json::to_vec(record).unwrap();
        let platform = platform.clone();
        let key = key.clone();
        async move {
            platform
                .write(
                    StorageArea::Ordinary,
                    vec![StorageWrite {
                        key,
                        value: Some(bytes),
                    }],
                )
                .await
                .unwrap();
        }
    };
    h.run(write(&legacy));

    let reopened = stash_runtime(&h);
    h.settle();
    assert!(reopened.new_threads().draft_key("closed").is_none());
    assert!(reopened.new_threads().draft_key("edited").is_none());

    legacy["state"]["draftsByThreadKey"]["edited"] = json!({"prompt": "Saved elsewhere"});
    h.run(write(&legacy));
    h.advance(500);
    assert!(saved_window_session(&h, "closed").is_none());
    assert!(saved_window_session(&h, "edited").is_some());
    assert_eq!(
        saved_window_draft(&h, "edited").unwrap()["prompt"],
        "Saved elsewhere"
    );
}

#[test]
fn empty_new_thread_sessions_are_pruned_when_unlinked() {
    let mut h = Harness::new("env");
    let runtime = stash_runtime(&h);
    h.settle();
    let drafts = runtime.composer_drafts();
    let id = "mapped-draft";
    seed_new_thread_stash_draft(&drafts, id, "");
    drafts
        .update(|document| {
            document["logicalProjectDraftThreadKeyByLogicalProjectKey"] =
                json!({"env:project": id});
            Ok(())
        })
        .unwrap();
    flush_window_drafts(&mut h, &drafts);
    assert!(saved_window_session(&h, id).is_some());

    drafts
        .update(|document| {
            document["logicalProjectDraftThreadKeyByLogicalProjectKey"] = json!({});
            Ok(())
        })
        .unwrap();
    flush_window_drafts(&mut h, &drafts);
    assert!(saved_window_session(&h, id).is_none());
    assert!(runtime.new_threads().draft_key(id).is_none());
}

#[test]
fn new_thread_stash_restore_cancels_if_the_draft_moves_while_loading_the_entry() {
    use t3_client::thread_views::composer::{stash_service, target::ComposerTarget};

    let mut h = Harness::new("env");
    seed_stash_entries(
        &h,
        json!([{"id":"parked","createdAt":"2026-01-01T00:00:00Z","prompt":"Parked prompt",
            "attachments":[],"droppedImageNames":[]}]),
    );
    let held_read = Rc::new(std::cell::RefCell::new(None));
    let runtime = t3_client::composition::ClientRuntime::new(
        RefusingWrites {
            inner: h.platform.clone(),
            held_read: held_read.clone(),
            namespace: Default::default(),
            held_yield: Default::default(),
        },
        t3_client::ClientStore::default(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        h.spawner(),
    );
    let id = "moving-draft";
    let stash = runtime.prompt_stash(ComposerTarget::Draft {
        draft_id: id.into(),
        environment_id: None,
    });
    h.settle();
    let drafts = runtime.composer_drafts();
    seed_new_thread_stash_draft(&drafts, id, "My draft");

    let (release, held) = futures::channel::oneshot::channel();
    *held_read.borrow_mut() = Some((stash_service::storage_key(), held));
    let operation = stash.restore("parked".into()).unwrap();
    let (finish, mut result) = futures::channel::oneshot::channel();
    h.spawn(async move { finish.send(operation.await).unwrap() });
    h.settle();
    assert!(result.try_recv().unwrap().is_none());
    assert!(
        held_read.borrow().is_none(),
        "restore reached the stash read"
    );
    drafts
        .update(|document| {
            document["draftThreadsByThreadKey"][id]["environmentId"] = json!("other-env");
            Ok(())
        })
        .unwrap();
    release.send(()).unwrap();
    h.settle();
    assert!(matches!(
        result.try_recv().unwrap(),
        Some(Err(t3_client::ClientError::Cancelled))
    ));
    assert_eq!(stash.snapshot().entries[0].id, "parked");
    assert_eq!(drafts.view_key(id).prompt.as_ref(), "My draft");
}

#[test]
fn new_thread_stash_retry_cancels_if_the_draft_moves_to_another_environment() {
    use t3_client::thread_views::composer::target::ComposerTarget;

    let mut h = Harness::new("env");
    let runtime = stash_runtime(&h);
    let id = "moving-draft";
    let stash = runtime.prompt_stash(ComposerTarget::Draft {
        draft_id: id.into(),
        environment_id: None,
    });
    h.settle();
    let drafts = runtime.composer_drafts();
    seed_new_thread_stash_draft(&drafts, id, "Keep this draft");
    flush_window_drafts(&mut h, &drafts);
    let other = stash_runtime(&h);
    h.settle();

    let release = h.platform.fake.defer_transaction();
    let operation = stash.stash_current();
    let (finish, mut result) = futures::channel::oneshot::channel();
    h.spawn(async move { finish.send(operation.await).unwrap() });
    h.settle();
    assert!(
        result.try_recv().unwrap().is_none(),
        "first transaction held"
    );
    drafts
        .update(|document| {
            document["draftThreadsByThreadKey"][id]["environmentId"] = json!("other-env");
            Ok(())
        })
        .unwrap();
    let other_drafts = other.composer_drafts();
    other_drafts
        .set_prompt(&key(), "Other window".into(), 12)
        .unwrap();
    flush_window_drafts(&mut h, &other_drafts);
    release.send(()).unwrap();
    h.settle();

    assert!(matches!(
        result.try_recv().unwrap(),
        Some(Err(t3_client::ClientError::Cancelled))
    ));
    assert!(stash.snapshot().entries.is_empty());
    assert_eq!(drafts.view_key(id).prompt.as_ref(), "Keep this draft");
    assert_eq!(
        saved_window_draft(&h, id).unwrap()["prompt"],
        "Keep this draft"
    );
    assert_eq!(
        saved_window_draft(&h, "env:thread").unwrap()["prompt"],
        "Other window"
    );
}

#[test]
fn a_failed_stash_flush_keeps_a_remote_edit_to_an_unmapped_new_thread_draft() {
    use t3_client::thread_views::composer::{target::ComposerTarget, web_models};
    use t3_contracts::provider_policy::RuntimeMode;

    let mut h = Harness::new("env");
    let window = stash_runtime(&h);
    let drafts = window.composer_drafts();
    let id = "new-thread-draft";
    let stash = window.prompt_stash(ComposerTarget::Draft {
        draft_id: id.into(),
        environment_id: Some(EnvironmentId("env".into())),
    });
    h.settle();
    drafts
        .update(|document| {
            document["draftThreadsByThreadKey"][id] = json!({
                "threadId": "a", "environmentId": "env", "projectId": "project",
                "createdAt": "2025-01-01T00:00:00.000Z"
            });
            web_models::set_runtime_mode(document, id, Some(RuntimeMode::FullAccess));
            web_models::set_prompt(document, id, "Saved text");
            Ok(())
        })
        .unwrap();
    flush_window_drafts(&mut h, &drafts);

    use t3_client::navigation::new_thread::Target;
    let other = stash_runtime(&h);
    let mut route = other.new_threads().watch(Target::Draft(id.into()));
    let (_, _route) = h.run(async move { (route.next().await.unwrap(), route) });
    let other_drafts = other.composer_drafts();

    let release = h.platform.fake.defer_transaction();
    let operation = stash.stash_current();
    let (finish, mut result) = futures::channel::oneshot::channel();
    h.spawn(async move { finish.send(operation.await).unwrap() });
    h.settle();
    assert!(result.try_recv().unwrap().is_none());
    h.platform.fake.fail_next_read("current");
    release.send(()).unwrap();
    h.settle();
    let completion = result
        .try_recv()
        .unwrap()
        .expect("stash completed")
        .unwrap();
    assert!(completion.notices.iter().any(|notice| {
        notice.title == "Prompt stashed, but the composer draft could not be saved"
    }));
    assert_eq!(stash.snapshot().entries[0].prompt, "Saved text");
    let committed = saved_window_draft(&h, id).unwrap();
    assert_eq!(committed["prompt"], "");
    assert_eq!(committed["runtimeMode"], "full-access");
    assert_eq!(&*drafts.view_key(id).prompt, "");

    h.platform
        .fake
        .emit(t3_client::platform::PlatformEvent::StorageChanged(
            storage_key(DraftFormat::Web),
        ));
    h.settle();
    other_drafts
        .update(|document| {
            web_models::set_prompt(document, id, "New remote draft");
            Ok(())
        })
        .unwrap();
    flush_window_drafts(&mut h, &other_drafts);
    h.platform
        .fake
        .emit(t3_client::platform::PlatformEvent::StorageChanged(
            storage_key(DraftFormat::Web),
        ));
    h.settle();
    h.advance(500);
    assert_eq!(&*drafts.view_key(id).prompt, "New remote draft");
    let saved = saved_window_draft(&h, id).unwrap();
    assert_eq!(saved["prompt"], "New remote draft");
    assert_eq!(saved["runtimeMode"], "full-access");
}

#[derive(Clone, Copy, Debug)]
enum StashedDraftField {
    Image,
    File,
    ThreadContext,
    Reply,
    InteractionMode,
    Model,
    Unknown,
}

impl StashedDraftField {
    fn set(self, drafts: &WindowDrafts, id: &str) -> String {
        use t3_client::thread_views::composer::web_content;

        let mut prompt = format!("{id} text");
        drafts.update(|document| {
            match self {
                Self::Image => {
                    let image = draft_image(id, &format!("{id}.gif"), STASH_GIF.into());
                    web_content::add_images(document, "env:a", &[image], false);
                }
                Self::File => {
                    let file = json!({
                        "id":id,"type":"file","name":format!("{id}.txt"),"sizeBytes":1,
                        "mimeType":"text/plain","file":"memory","uploadedAttachmentId":format!("asset-{id}"),
                        "uploadEnvironmentId":"env"
                    });
                    web_content::add_files(document, "env:a", &[file], false, false);
                    prompt.push_str(&format!(" [File](t3-context://v1/file/file_{id}) end"));
                }
                Self::ThreadContext => {
                    document["draftsByThreadKey"]["env:a"]["threadContexts"] = json!([
                        {"version":1,"kind":"thread","contextId":format!("thread_{id}"),
                         "label":id,"title":id,"threadId":id,"environmentId":"env"}
                    ]);
                    prompt.push_str(&format!(" [{id}](t3-context://v1/thread/thread_{id}) end"));
                }
                Self::Reply => {
                    document["draftsByThreadKey"]["env:a"]["replyTo"] = json!({
                        "version":1,"kind":"response","contextId":format!("response_{id}"),
                        "label":id,"itemId":id,"citation":{"version":1,"environmentId":"env",
                            "threadId":"a","messageId":id,"text":"quote","start":0,"end":5,
                            "prefix":"","suffix":""}
                    });
                }
                Self::InteractionMode => {
                    document["draftsByThreadKey"]["env:a"]["interactionMode"] =
                        json!(if id == "later" { "default" } else { "plan" });
                }
                Self::Model => {
                    let row = &mut document["draftsByThreadKey"]["env:a"];
                    row["modelSelectionByProvider"] = json!({
                        "codex":{"instanceId":"codex","model":format!("model-{id}"),
                                 "options":[{"id":"effort","value":id}]}
                    });
                    row["activeProvider"] = json!("codex");
                }
                Self::Unknown => {
                    document["draftsByThreadKey"]["env:a"]["future"] = json!({"keep":id});
                }
            }
            Ok(())
        }).unwrap();
        drafts
            .set_prompt(&window_thread("a"), prompt.clone(), 3)
            .unwrap();
        prompt
    }

    fn assert_later(self, draft: &serde_json::Value, case: &str) {
        match self {
            Self::Image => {
                for field in ["images", "persistedAttachments", "attachments"] {
                    if let Some(images) = draft[field].as_array() {
                        // The live row may still carry the older storage-only attachments field.
                        if field != "attachments" || draft["images"].is_null() {
                            assert_eq!(images.len(), 1, "{case} / {field}");
                            assert_eq!(images[0]["id"], "later", "{case} / {field}");
                        }
                    }
                }
                let images = draft["images"]
                    .as_array()
                    .or(draft["attachments"].as_array())
                    .unwrap();
                assert_eq!(images[0]["id"], "later", "{case}");
                assert!(
                    draft["nonPersistedImageIds"]
                        .as_array()
                        .is_none_or(Vec::is_empty),
                    "{case}"
                );
            }
            Self::File => assert_eq!(draft["files"][0]["id"], "later", "{case}"),
            Self::ThreadContext => {
                assert_eq!(
                    draft["threadContexts"][0]["contextId"], "thread_later",
                    "{case}"
                );
            }
            Self::Reply => assert_eq!(draft["replyTo"]["contextId"], "response_later", "{case}"),
            Self::InteractionMode => assert_eq!(draft["interactionMode"], "default", "{case}"),
            Self::Model => {
                let model = &draft["modelSelectionByProvider"]["codex"];
                assert_eq!(draft["activeProvider"], "codex", "{case}");
                assert_eq!(model["model"], "model-later", "{case}");
                assert_eq!(
                    model["options"],
                    json!([{"id":"effort","value":"later"}]),
                    "{case}"
                );
            }
            Self::Unknown => assert_eq!(draft["future"], json!({"keep":"later"}), "{case}"),
        }
    }
}

fn check_field_after_failed_stash_flush(
    field: StashedDraftField,
    keep_mode: bool,
    reopen: bool,
    edit_during_write: bool,
) {
    use t3_client::thread_views::composer::{target::ComposerTarget, web_models};
    use t3_contracts::provider_policy::RuntimeMode;

    let case =
        format!("{field:?}, retain mode={keep_mode}, reopen={reopen}, edit={edit_during_write}");
    let mut h = Harness::new("env");
    let mut window = stash_runtime(&h);
    h.settle();
    let seed = window.composer_drafts();
    if keep_mode {
        seed.update(|document| {
            web_models::set_runtime_mode(document, "env:a", Some(RuntimeMode::FullAccess));
            Ok(())
        })
        .unwrap();
    }
    let parked = field.set(&seed, "before");
    flush_window_drafts(&mut h, &seed);
    if reopen {
        window = stash_runtime(&h);
        h.settle();
    }
    let thread = window_thread("a");
    let stash = window.prompt_stash(ComposerTarget::Thread(thread.clone()));
    let drafts = window.composer_drafts();
    h.settle();
    let release = h.platform.fake.defer_transaction();
    let operation = stash.stash_current();
    let (finish, mut result) = futures::channel::oneshot::channel();
    h.spawn(async move { finish.send(operation.await).unwrap() });
    h.settle();
    assert!(result.try_recv().unwrap().is_none(), "{case}");
    let edited = edit_during_write.then(|| field.set(&drafts, "later"));
    h.platform.fake.fail_next_read("current");
    release.send(()).unwrap();
    h.settle();
    let completion = result
        .try_recv()
        .unwrap()
        .expect("stash completed")
        .unwrap();
    assert!(
        completion.notices.iter().any(|notice| {
            notice.title == "Prompt stashed, but the composer draft could not be saved"
        }),
        "{case}"
    );
    assert_eq!(stash.snapshot().entries[0].prompt, parked, "{case}");

    let other = stash_runtime(&h);
    h.settle();
    let other_drafts = other.composer_drafts();
    other_drafts
        .set_prompt(&thread, "Other window".into(), 4)
        .unwrap();
    flush_window_drafts(&mut h, &other_drafts);
    let remote = saved_window_draft(&h, "env:a").unwrap();
    h.platform
        .fake
        .emit(t3_client::platform::PlatformEvent::StorageChanged(
            storage_key(DraftFormat::Web),
        ));
    h.settle();
    let prompt = edited.as_deref().unwrap_or("Other window");
    assert_eq!(&*drafts.view(&thread).prompt, prompt, "{case}");
    h.advance(500);
    let live = drafts.document().borrow()["draftsByThreadKey"]["env:a"].clone();
    let saved = saved_window_draft(&h, "env:a").unwrap();
    assert_eq!(live["prompt"], prompt, "{case}");
    assert_eq!(saved["prompt"], prompt, "{case}");
    if edit_during_write {
        field.assert_later(&live, &case);
        field.assert_later(&saved, &case);
    } else {
        assert_eq!(saved, remote, "{case}");
    }
}

#[test]
fn a_failed_stash_flush_preserves_remote_saves_and_concurrent_edits_for_each_draft_field() {
    for field in [
        StashedDraftField::Image,
        StashedDraftField::File,
        StashedDraftField::ThreadContext,
        StashedDraftField::Reply,
        StashedDraftField::InteractionMode,
        StashedDraftField::Model,
        StashedDraftField::Unknown,
    ] {
        for keep_mode in [false, true] {
            for reopen in [false, true] {
                for edit_during_write in [false, true] {
                    check_field_after_failed_stash_flush(
                        field,
                        keep_mode,
                        reopen,
                        edit_during_write,
                    );
                }
            }
        }
    }
}
