//! Current composer actions, derived from the destination and the authoritative draft.
use crate::{ClientError, composition::ClientRuntime, platform::Platform, types::ThreadKey};
use futures::{StreamExt, stream::LocalBoxStream};
use std::{cell::RefCell, rc::Rc};
use t3_contracts::{
    orchestration_v2::*, orchestration_v2_id_table::IdOrIndex,
    rpc::WsOrchestrationV2DispatchCommandRpc,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FollowUpBehavior {
    Queue,
    Steer,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingActionState {
    pub question_index: usize,
    pub is_last_question: bool,
    pub can_advance: bool,
    pub is_responding: bool,
    pub is_complete: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrimaryActionState {
    pub pending_action: Option<PendingActionState>,
    pub can_operate_thread: bool,
    pub is_running: bool,
    pub can_interrupt: bool,
    pub run_id: Option<String>,
    pub follow_up_behavior: Option<FollowUpBehavior>,
    pub can_steer: bool,
    pub is_send_busy: bool,
    pub send_disabled_reason: Option<String>,
    pub is_environment_unavailable: bool,
    pub is_preparing_worktree: bool,
    pub has_sendable_content: bool,
    pub can_resume: bool,
}

type CachedThreadFacts = (Rc<OrchestrationV2ThreadProjection>, Rc<ThreadFacts>);

#[derive(Clone)]
pub struct ComposerActionsSession<P: Platform + Clone + 'static> {
    runtime: ClientRuntime<P>,
    key: ThreadKey,
    view: Rc<RefCell<Option<Rc<PrimaryActionState>>>>,
    facts: Rc<RefCell<Option<CachedThreadFacts>>>,
    derivations: Rc<std::cell::Cell<u64>>,
}

impl<P: Platform + Clone + 'static> ComposerActionsSession<P> {
    pub fn new(runtime: ClientRuntime<P>, key: ThreadKey) -> Self {
        Self {
            runtime,
            key,
            view: Rc::default(),
            facts: Rc::default(),
            derivations: Rc::default(),
        }
    }

    fn thread_facts(
        &self,
        projection: Option<&Rc<OrchestrationV2ThreadProjection>>,
    ) -> Rc<ThreadFacts> {
        let Some(projection) = projection else {
            return Rc::new(derive_thread_facts(None));
        };
        let mut cached = self.facts.borrow_mut();
        if let Some((source, facts)) = cached.as_ref()
            && Rc::ptr_eq(source, projection)
        {
            return facts.clone();
        }
        self.derivations.set(self.derivations.get() + 1);
        let facts = Rc::new(derive_thread_facts(Some(&**projection)));
        *cached = Some((projection.clone(), facts.clone()));
        facts
    }

    pub async fn set_follow_up_behavior(
        &self,
        behavior: FollowUpBehavior,
    ) -> Result<(), crate::ClientError> {
        self.runtime
            .composer_preferences()
            .update(|settings| {
                settings.follow_up_behavior = match behavior {
                    FollowUpBehavior::Queue => {
                        t3_contracts::settings::ClientSettingsSchemaFollowUpBehavior::Queue
                    }
                    FollowUpBehavior::Steer => {
                        t3_contracts::settings::ClientSettingsSchemaFollowUpBehavior::Steer
                    }
                }
            })
            .await
    }

    pub fn changes(&self) -> LocalBoxStream<'static, ()> {
        futures::stream::select_all(vec![
            self.runtime.timeline_rewind().changes(&self.key),
            self.runtime.composer_drafts().changes(),
            self.runtime.message_changes(),
            self.runtime.composer_preferences().changes(),
            self.runtime.pending_user_input(&self.key).changes(),
        ])
        .boxed_local()
    }

    pub fn snapshot(&self) -> Rc<PrimaryActionState> {
        let question = self.runtime.pending_user_input(&self.key).view();
        let model_session = self.runtime.composer_models(&self.key);
        let models = model_session.snapshot();
        let target = question.as_ref().map_or_else(
            || super::target::ComposerTarget::Thread(self.key.clone()),
            |view| super::target::ComposerTarget::Draft {
                draft_id: view.question_draft_key.clone(),
                environment_id: Some(self.key.environment.clone()),
            },
        );
        let attachments = self.runtime.composer_attachments(&target).ok();
        let attachment_reason = attachments.as_ref().and_then(|attachments| {
            attachments.block_reason().or_else(|| {
                attachments
                    .draft_attachments()
                    .err()
                    .map(|error| error.to_string())
            })
        });
        let prepared = attachments
            .as_ref()
            .and_then(|attachments| attachments.draft_attachments().ok())
            .unwrap_or_default();
        let snapshot = self.runtime.store().snapshot();
        let environment = snapshot.environments.get(&self.key.environment);
        let thread = environment.and_then(|e| e.threads.get(&self.key.thread));
        let projection = thread.and_then(|t| t.projection.as_deref());
        let session = self
            .runtime
            .client(&self.key.environment)
            .and_then(|c| c.session());
        let command = serde_json::from_value::<OrchestrationV2Command>(serde_json::json!({
            "type":"thread.stop", "commandId":"availability", "threadId": self.key.thread
        }))
        .expect("thread stop availability input");
        let can_operate = session
            .as_ref()
            .is_some_and(|s| s.available::<WsOrchestrationV2DispatchCommandRpc>(&command));
        let unavailable = session.is_none();
        let facts = self.thread_facts(thread.and_then(|t| t.projection.as_ref()));
        let pending = self.runtime.pending_messages(&self.key);
        let busy = pending.iter().any(|p| {
            matches!(
                p.state,
                super::send::SendState::Preparing
                    | super::send::SendState::Dispatching
                    | super::send::SendState::AwaitingConfirmation
            )
        });
        let document = self.runtime.composer_drafts().document();
        let document = document.borrow();
        let draft = &document["draftsByThreadKey"]
            [self.runtime.composer_drafts().editor_draft_key(&self.key)];
        let prompt = draft["prompt"].as_str().unwrap_or_default();
        let references = std::cell::LazyCell::new(|| {
            crate::view_logic::context_references::collect_references(prompt)
        });
        let referenced = |kind: super::web_context::Kind| {
            draft[kind.field()]
                .as_array()
                .into_iter()
                .flatten()
                .filter({
                    let references = &references;
                    move |record| {
                        let id = kind.id(record);
                        references.iter().any(|reference| {
                            reference.kind == kind.wire() && reference.context_id == id
                        })
                    }
                })
        };
        let contexts = referenced(super::web_context::Kind::Terminal)
            .filter_map(|c| {
                Some(crate::view_logic::chat_view::TerminalContextDraft {
                    id: c["id"].as_str()?.into(),
                    terminal_label: c["terminalLabel"].as_str().unwrap_or_default().into(),
                    line_start: c["lineStart"].as_u64().unwrap_or(0),
                    line_end: c["lineEnd"].as_u64().unwrap_or(0),
                    text: c["text"].as_str().unwrap_or_default().into(),
                })
            })
            .collect::<Vec<_>>();
        let count = |field: &str| draft[field].as_array().map_or(0, Vec::len);
        let review_contexts = referenced(super::web_context::Kind::Preview).count()
            + referenced(super::web_context::Kind::Review).count();
        let content = crate::view_logic::chat_view::derive_composer_send_state(
            prompt,
            count("images"),
            count("files"),
            &contexts,
            review_contexts,
        );
        drop(document);
        let follow_up = if facts.pending_approval {
            Some(FollowUpBehavior::Steer)
        } else {
            match self
                .runtime
                .composer_preferences()
                .snapshot()
                .follow_up_behavior
            {
                t3_contracts::settings::ClientSettingsSchemaFollowUpBehavior::Queue => {
                    Some(FollowUpBehavior::Queue)
                }
                t3_contracts::settings::ClientSettingsSchemaFollowUpBehavior::Steer => {
                    Some(FollowUpBehavior::Steer)
                }
            }
        };
        let compact_request_active = (busy
            && pending.last().is_some_and(|message| {
                crate::view_logic::chat_view::is_compact_command_message(
                    true,
                    &message.message.text,
                    message.message.attachments.len(),
                )
            }))
            || facts.compact_message_active;
        let can_steer = !crate::operations::compaction_blocks_steering(
            compact_request_active && !facts.compaction_settled,
            facts.compaction_running,
            facts.steers_during_compaction,
            facts
                .run_message
                .as_ref()
                .map(|(text, attachments)| (text.as_str(), *attachments)),
        );
        let reason = if !can_operate {
            Some("This connection cannot change threads.".into())
        } else if self
            .runtime
            .timeline_rewind()
            .rewind_state(&self.key)
            .reverting
        {
            Some("Rewinding conversation".into())
        } else if projection.is_none() {
            Some("Messages loading".into())
        } else {
            environment
                .and_then(|e| e.config.as_ref())
                .zip(projection)
                .and_then(|(config, projection)| {
                    let mut settings = super::delivery_policy::ThreadSettings {
                        model_selection: models.selection.clone(),
                        runtime_mode: projection.thread.runtime_mode,
                        interaction_mode: projection.thread.interaction_mode,
                    };
                    if question.is_none() {
                        match model_session.next_turn_permissions() {
                            Ok(Some(next)) => settings = next,
                            Ok(None) => {}
                            Err(ClientError::InvalidPayload(reason)) => return Some(reason),
                            Err(error) => return Some(error.to_string()),
                        }
                    }
                    let project = match &projection.thread.project_id {
                        IdOrIndex::Id(id) => Some(id),
                        IdOrIndex::Index(_) => None,
                    };
                    attachment_reason.clone().or_else(|| {
                        super::send_policy::composer_block_reason(
                            config, project, &prepared, &settings,
                        )
                    })
                })
        };
        let next = PrimaryActionState {
            pending_action: question.as_ref().map(|view| PendingActionState {
                question_index: view.question_index,
                is_last_question: view.is_last_question,
                can_advance: !view.response_disabled,
                is_responding: view.is_responding,
                is_complete: view.is_complete,
            }),
            can_operate_thread: can_operate,
            is_running: facts.running,
            can_interrupt: can_operate && facts.can_interrupt_running,
            run_id: facts.run_id.clone(),
            follow_up_behavior: follow_up,
            can_steer,
            is_send_busy: busy,
            send_disabled_reason: reason,
            is_environment_unavailable: unavailable,
            is_preparing_worktree: facts.preparing,
            has_sendable_content: content.has_sendable_content,
            can_resume: facts.can_resume,
        };
        let mut cached = self.view.borrow_mut();
        if let Some(prior) = cached.as_ref().filter(|prior| ***prior == next) {
            return prior.clone();
        }
        let next = Rc::new(next);
        *cached = Some(next.clone());
        next
    }
}

/// What the primary actions read from the thread projection alone. Derived once per projection
/// (`Rc` identity), so a draft keystroke does not re-derive the thread's runtime.
#[derive(Debug, Default, PartialEq)]
struct ThreadFacts {
    running: bool,
    preparing: bool,
    pending_approval: bool,
    compact_message_active: bool,
    compaction_settled: bool,
    compaction_running: bool,
    steers_during_compaction: bool,
    run_message: Option<(String, usize)>,
    can_interrupt_running: bool,
    run_id: Option<String>,
    can_resume: bool,
}

fn derive_thread_facts(projection: Option<&OrchestrationV2ThreadProjection>) -> ThreadFacts {
    use crate::thread_views::threads::{execution, workflows};
    let millis =
        |date: &t3_contracts::wire::WireDateTime| crate::time::epoch_ms(&date.0).unwrap_or(0);
    let runtime = projection.and_then(|p| execution::derive_thread_structure_runtime(p, &millis));
    let resumable =
        projection.and_then(|p| execution::derive_resumable_run_id(p, runtime.as_ref(), &millis));
    let run = projection.and_then(workflows::resolve_active_thread_run);
    let runtime_view = runtime
        .as_ref()
        .map(|r| crate::view_logic::session::RuntimeView {
            status: r.status.clone(),
            active_run_id: r.active_run_id.clone(),
            activity_started_at: r
                .activity_started_at
                .as_ref()
                .map(|value| Some(value.0.clone())),
        });
    let phase = crate::view_logic::session::derive_phase(runtime_view.as_ref());
    let running = matches!(
        phase,
        crate::view_logic::session::SessionPhase::Connecting
            | crate::view_logic::session::SessionPhase::Running
    );
    let preparing = run.is_some_and(|r| {
        matches!(
            r.status,
            OrchestrationV2RunStatus::Preparing | OrchestrationV2RunStatus::Starting
        )
    });
    let pending_approval = projection.is_some_and(|p| {
        !crate::thread_views::requests::derive_pending(&p.runtime_requests, &p.turn_items)
            .approvals
            .is_empty()
    });
    let activity = projection.and_then(|p| execution::derive_thread_activity_run(p, &millis));
    let activity_id = activity.as_ref().map(|run| &run.run_id);
    let activity_view = activity
        .as_ref()
        .map(|run| crate::view_logic::session::RunView {
            run_id: run.run_id.clone(),
            status: run.status.clone(),
            started_at: run.started_at.as_ref().map(|at| at.0.clone()),
            requested_at: Some(run.requested_at.0.clone()),
            completed_at: run.completed_at.as_ref().map(|at| at.0.clone()),
        });
    let compact_message_active = projection.is_some_and(|p| {
        p.visible_turn_items
            .iter()
            .rev()
            .find_map(|row| match &row.item {
                OrchestrationV2TurnItem::UserMessage(message) => Some(message),
                _ => None,
            })
            .is_some_and(|message| {
                crate::view_logic::chat_view::is_compact_command_message(
                    true,
                    &message.text,
                    message.attachments.len(),
                ) && activity_id.is_some()
                    && message.run_id.as_ref() == activity_id
                    && !crate::view_logic::session::is_latest_run_settled(
                        activity_view.as_ref(),
                        runtime_view.as_ref(),
                    )
            })
    });
    let compaction_settled = projection.is_some_and(|p| p.visible_turn_items.iter().any(|row| {
            matches!(&row.item, OrchestrationV2TurnItem::Compaction(item)
                if activity_id.is_some() && item.run_id.as_ref() == activity_id && matches!(item.status,
                    OrchestrationV2TurnItemStatus::Completed | OrchestrationV2TurnItemStatus::Failed
                    | OrchestrationV2TurnItemStatus::Interrupted | OrchestrationV2TurnItemStatus::Cancelled))
        }));
    let active_run_id = runtime.as_ref().and_then(|run| run.active_run_id.as_ref());
    let compaction_running = projection.is_some_and(|p| {
        p.visible_turn_items.iter().any(|row| {
            matches!(&row.item, OrchestrationV2TurnItem::Compaction(item)
                if item.run_id.is_some() && item.run_id.as_ref() == active_run_id
                    && item.status == OrchestrationV2TurnItemStatus::Running)
        })
    });
    let run_message = projection.and_then(|p| {
        let run = p.runs.iter().find(|run| Some(&run.id) == active_run_id)?;
        p.messages
            .iter()
            .find(|message| message.id == run.user_message_id)
    });
    ThreadFacts {
        running,
        preparing,
        pending_approval,
        compact_message_active,
        compaction_settled,
        compaction_running,
        steers_during_compaction: workflows::thread_steers_during_compaction(projection),
        run_message: run_message.map(|message| (message.text.clone(), message.attachments.len())),
        can_interrupt_running: crate::view_logic::session::derive_can_interrupt_running_thread(
            projection.is_some(),
            runtime_view.as_ref(),
        ),
        run_id: runtime.as_ref().and_then(|r| match &r.active_run_id {
            Some(IdOrIndex::Id(id)) => Some(id.0.clone()),
            _ => None,
        }),
        can_resume: projection.is_some_and(|p| {
            execution::can_resume_thread(
                &p.runtime_requests,
                resumable.as_ref(),
                p.runs.iter().any(|r| r.queue_held == Some(Some(true))),
            )
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{executor::LocalPool, task::LocalSpawnExt};

    fn seeded(
        threads: &[(&str, &str)],
    ) -> (
        LocalPool,
        crate::ClientStore,
        ClientRuntime<crate::testing::FakePlatform>,
        ThreadKey,
        crate::types::Generation,
    ) {
        use crate::testing::environment;
        use serde_json::{from_value, json};
        let pool = LocalPool::new();
        let spawner = pool.spawner();
        let store = crate::ClientStore::default();
        let key = ThreadKey {
            environment: crate::types::EnvironmentId("env".into()),
            thread: crate::types::ThreadId("thread".into()),
        };
        let session = store.begin_session(key.environment.clone());
        store.apply_shell(
            &key.environment,
            session,
            vec![
                from_value(json!({"kind":"snapshot","snapshot":environment::shell(threads)}))
                    .expect("shell snapshot"),
                from_value(json!({"kind":"synchronized"})).expect("synchronized"),
            ],
        );
        store
            .apply_thread(
                key.clone(),
                session,
                vec![
                    from_value(json!({"kind":"snapshot","snapshotSequence":1,
                        "projection":environment::projection("thread","Thread",json!([]),json!([]))}))
                    .expect("thread snapshot"),
                    from_value(json!({"kind":"synchronized"})).expect("synchronized"),
                ],
            )
            .expect("thread applies");
        let runtime = ClientRuntime::new(
            crate::testing::FakePlatform::default(),
            store.clone(),
            t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
            Rc::new(move |future| {
                spawner.spawn_local(future).expect("spawn");
            }),
        );
        (pool, store, runtime, key, session)
    }

    fn managed_composer(
        approved_thread: bool,
    ) -> (
        LocalPool,
        ClientRuntime<crate::testing::environment::EnvironmentPlatform>,
        ThreadKey,
    ) {
        use crate::testing::environment::{self, FakeEnvironment};
        use serde_json::json;
        let mut pool = LocalPool::new();
        let spawner = pool.spawner();
        let spawn: crate::composition::Spawner =
            Rc::new(move |future| spawner.spawn_local(future).unwrap());
        let server = FakeEnvironment::new("env", spawn.clone());
        server.edit_config(|config| {
            config["managedPolicy"] = json!({
                "organization": "Acme", "lockedSettings": [],
                "limits": { "maxRuntimeMode": "approval-required" },
            });
        });
        server.set_shell(environment::shell(&[("thread", "Thread")]));
        let mut projection = environment::projection("thread", "Thread", json!([]), json!([]));
        if approved_thread {
            projection["thread"]["runtimeMode"] = json!("approval-required");
        }
        server.set_thread("thread", projection);
        let runtime = ClientRuntime::new(
            server.platform(),
            crate::ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        let key = ThreadKey {
            environment: crate::types::EnvironmentId("env".into()),
            thread: crate::types::ThreadId("thread".into()),
        };
        pool.run_until(runtime.pair(server.pairing())).unwrap();
        pool.run_until(runtime.composer_drafts().load()).unwrap();
        runtime.open_thread(&key);
        pool.run_until_stalled();

        (pool, runtime, key)
    }

    #[test]
    fn choosing_a_managed_allowed_mode_reenables_the_primary_send_action() {
        use t3_contracts::provider_policy::RuntimeMode;
        let (_pool, runtime, key) = managed_composer(false);
        let actions = runtime.composer_primary_actions(&key);
        assert_eq!(
            actions.snapshot().send_disabled_reason.as_deref(),
            Some("Acme limits threads to Supervised.")
        );
        runtime
            .composer_models(&key)
            .set_permissions(None, RuntimeMode::ApprovalRequired)
            .unwrap();
        assert_eq!(actions.snapshot().send_disabled_reason, None);
    }

    #[test]
    fn a_denied_permission_choice_keeps_the_draft_unchanged() {
        use t3_contracts::provider_policy::RuntimeMode;
        let (_pool, runtime, key) = managed_composer(true);
        let models = runtime.composer_models(&key);
        let drafts = runtime.composer_drafts();
        let before = drafts.document().borrow().clone();
        let result = models.set_permissions(None, RuntimeMode::FullAccess);
        assert!(
            matches!(result, Err(ClientError::InvalidPayload(reason)) if reason == "Acme limits threads to Supervised.")
        );
        assert_eq!(*drafts.document().borrow(), before);
    }

    #[test]
    fn a_denied_draft_permission_blocks_a_turn_but_not_an_active_answer() {
        use serde_json::json;
        use t3_contracts::provider_policy::RuntimeMode;
        let (mut pool, runtime, key) = managed_composer(true);
        let drafts = runtime.composer_drafts();
        let id = drafts.thread_draft_key(&key);
        drafts
            .update(|document| {
                super::super::web_models::set_runtime_mode(
                    document,
                    &id,
                    Some(RuntimeMode::FullAccess),
                );
                Ok(())
            })
            .unwrap();
        let models = runtime.composer_models(&key);
        assert!(
            matches!(models.next_turn_permissions(), Err(ClientError::InvalidPayload(reason)) if reason == "Acme limits threads to Supervised.")
        );
        let actions = runtime.composer_primary_actions(&key);
        assert_eq!(
            actions.snapshot().send_disabled_reason.as_deref(),
            Some("Acme limits threads to Supervised.")
        );

        let store = runtime.store();
        let generation = store.snapshot().environments[&key.environment].session;
        let now = crate::testing::environment::NOW;
        store.update_thread(&key, generation, |thread| {
            let projection = Rc::make_mut(thread.projection.as_mut().unwrap());
            projection.runtime_requests.push(serde_json::from_value(json!({
                "id":"request","nodeId":"node","providerTurnId":null,"nativeRequestRef":null,
                "kind":"user_input","status":"pending","responseCapability":{"type":"live","providerSessionId":"session"},
                "createdAt":now,"resolvedAt":null
            })).unwrap());
            projection.turn_items.push(serde_json::from_value(json!({
                "type":"user_input_request","id":"input","threadId":"thread","runId":null,
                "nodeId":"node","providerThreadId":null,"providerTurnId":null,"nativeItemRef":null,
                "parentItemId":null,"ordinal":0,"status":"running","title":null,"startedAt":null,"completedAt":null,
                "updatedAt":now,"requestId":"request","questions":[{"id":"answer","header":"Question","question":"Continue?","options":[]}]
            })).unwrap());
            true
        });
        pool.run_until_stalled();
        let active = actions.snapshot();
        assert!(active.pending_action.is_some());
        assert_eq!(active.send_disabled_reason, None);
    }

    #[test]
    fn undo_only_records_do_not_enable_send() {
        use serde_json::json;

        let (mut pool, _, runtime, key, _) = seeded(&[("thread", "Thread")]);
        pool.run_until_stalled();
        let actions = runtime.composer_primary_actions(&key);
        let drafts = runtime.composer_drafts();
        let id = drafts.editor_draft_key(&key);
        for (field, kind) in [
            ("terminalContexts", "terminal"),
            ("previewAnnotations", "preview-annotation"),
            ("reviewComments", "review-comment"),
        ] {
            let draft = drafts.document();
            draft.borrow_mut()["draftsByThreadKey"][&id] = json!({
                "prompt": " ",
                field: [{"id":"kept-for-undo","text":"output"}],
            });
            assert!(
                !actions.snapshot().has_sendable_content,
                "{field} without its chip"
            );
            let reference = super::super::web_drafts::kind_context_id(kind, "kept-for-undo");
            for (link_kind, link_id) in [("file", reference.as_str()), (kind, "other-context")] {
                draft.borrow_mut()["draftsByThreadKey"][&id]["prompt"] =
                    json!(format!("[Other](t3-context://v1/{link_kind}/{link_id})"));
                assert!(
                    !actions.snapshot().has_sendable_content,
                    "{field} with a different chip"
                );
            }
            draft.borrow_mut()["draftsByThreadKey"][&id]["prompt"] =
                json!(format!("[Context](t3-context://v1/{kind}/{reference})"));
            assert!(
                actions.snapshot().has_sendable_content,
                "{field} with its chip restored"
            );
        }
    }

    #[test]
    fn typing_reuses_the_threads_derived_facts_until_its_projection_changes() {
        let (mut pool, store, runtime, key, session) = seeded(&[("thread", "Thread")]);
        pool.run_until_stalled();
        let actions = runtime.composer_primary_actions(&key);
        assert!(!actions.snapshot().has_sendable_content);
        let drafts = runtime.composer_drafts();
        for (index, prompt) in ["h", "he", "hel", "hell", "hello"].into_iter().enumerate() {
            drafts
                .set_prompt(&key, prompt.into(), index + 1)
                .expect("draft is writable");
            assert!(actions.snapshot().has_sendable_content);
        }
        assert_eq!(
            actions.derivations.get(),
            1,
            "one derivation for five keystrokes"
        );
        store.update_thread(&key, session, |thread| {
            thread.projection.as_mut().map(Rc::make_mut).is_some()
        });
        actions.snapshot();
        actions.snapshot();
        assert_eq!(
            actions.derivations.get(),
            2,
            "a new projection is derived once"
        );
    }
}
