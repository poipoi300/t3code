use super::{
    worktree::{
        Cancellation, DRAFT_SUBMISSION, DraftSetup, DraftSubmission, DraftTarget, setup_rpc_error,
    },
    *,
};
use crate::{
    rpc::{RpcEndpoint, SessionEndpoint},
    services::sessions::SessionBoundAction,
    thread_views::composer::send::SendService,
    view_logic::chat_view::worktree_setup_agent_started,
};
use futures::stream::FusedStream;
use t3_contracts::{base_schemas::MessageId, worktree_setup::WorktreeSetupPhase};

type DraftBinding = SessionBoundAction<DraftTarget>;

enum Submission {
    Promoted(ThreadKey),
    WorkLocally(DraftBinding),
}

struct Busy(Rc<NewThreadState>, String);
impl Drop for Busy {
    fn drop(&mut self) {
        self.0.busy.borrow_mut().remove(&self.1);
        self.0.changed.invalidate();
    }
}
struct ScopedSubmission<'a, P: Platform + Clone + 'static> {
    service: NewThreadRuntime<P>,
    send: &'a SendService<P, SessionEndpoint>,
    target: DraftTarget,
    message: MessageId,
}

impl<P: Platform + Clone + 'static> Drop for ScopedSubmission<'_, P> {
    fn drop(&mut self) {
        let service = &self.service;
        let id = &self.target.id;
        let submission = DraftSubmission::read(
            &service.drafts.document().borrow()["draftThreadsByThreadKey"][id],
            &self.target,
        )
        .filter(|submission| submission.message == self.message);
        if submission
            .as_ref()
            .is_some_and(|submission| submission.settled)
        {
            return;
        }
        service.state.setups.borrow_mut().remove(id);
        let maybe_sent = self.send.draft_send_may_have_landed(&self.message);
        if submission.is_some() && !maybe_sent {
            let id = id.clone();
            if let Err(error) = service.drafts.update(Box::new(move |doc| {
                doc["draftThreadsByThreadKey"][id]
                    .as_object_mut()
                    .map(|session| session.remove(DRAFT_SUBMISSION));
                Ok(())
            })) {
                log::warn!("Could not clear an unsent draft submission: {error}");
            }
        }
    }
}

impl<P: Platform + Clone + 'static> NewThreadRuntime<P> {
    fn ensure_submission_target(&self, id: &str, captured: &Value) -> Result<(), ClientError> {
        let document = self.drafts.document();
        let changed = ["environmentId", "threadId", "projectId"]
            .iter()
            .any(|field| {
                document.borrow()["draftThreadsByThreadKey"][id][*field] != captured[*field]
            });
        if !changed {
            return Ok(());
        }
        let id = id.to_owned();
        self.drafts.update(Box::new(move |doc| {
            web_drafts::mark_promoting(doc, &id, Some(&Value::Null));
            Ok(())
        }))?;
        Err(ClientError::Cancelled)
    }
    pub async fn submit(
        &self,
        id: String,
        revision: u64,
        mode: ComposerDispatchMode,
    ) -> Result<ThreadKey, ClientError> {
        self.submit_selected(id, revision, mode, Rc::new(|| true))
            .await
    }

    pub async fn submit_selected(
        &self,
        id: String,
        revision: u64,
        mode: ComposerDispatchMode,
        selected: Rc<dyn Fn() -> bool>,
    ) -> Result<ThreadKey, ClientError> {
        let result: Result<ThreadKey, ClientError> = async {
            match self
                .submit_inner(&id, revision, mode, selected.clone(), None)
                .await?
            {
                Submission::Promoted(key) => Ok(key),
                Submission::WorkLocally(binding) => {
                    match self
                        .submit_inner(
                            &id,
                            self.drafts.view(&id).revision,
                            ComposerDispatchMode::Auto,
                            selected,
                            Some(binding),
                        )
                        .await?
                    {
                        Submission::Promoted(key) => Ok(key),
                        Submission::WorkLocally(_) => {
                            unreachable!("a local launch has no setup to cancel")
                        }
                    }
                }
            }
        }
        .await;
        if let Err(error) = &result {
            self.state
                .errors
                .borrow_mut()
                .insert(Target::Draft(id), error.to_string());
            self.state.changed.invalidate();
        }
        result
    }

    async fn submit_inner(
        &self,
        id: &str,
        revision: u64,
        mode: ComposerDispatchMode,
        selected: Rc<dyn Fn() -> bool>,
        local_binding: Option<DraftBinding>,
    ) -> Result<Submission, ClientError> {
        self.drafts.load().await?;
        let authority = self.drafts.view(id);
        if authority.revision != revision {
            return Err(ClientError::Cancelled);
        }
        if !selected() {
            return Err(ClientError::SessionChanged);
        }
        if !authority.writable {
            return Err(ClientError::InvalidPayload(
                "The composer draft is not writable.".into(),
            ));
        }
        let mut target = self.draft_target(id).ok_or(ClientError::SessionChanged)?;
        let mut revision = revision;
        if let Some(binding) = &local_binding {
            binding.check(&self.runtime, Some(&target))?;
        }
        let key = &target.key;
        if !self.can_operate(key) {
            return Err(if local_binding.is_some() {
                ClientError::SessionChanged
            } else {
                ClientError::PermissionDenied {
                    method: "orchestration.dispatchCommand".into(),
                }
            });
        }
        let prior = self.draft_submission(&target);
        if prior.as_ref().is_some_and(|submission| !submission.settled)
            || self.runtime.pending_messages(key).iter().any(|message| {
                !matches!(message.state, SendState::Restored { .. })
                    && (prior.is_none() || !matches!(message.state, SendState::Accepted { .. }))
            })
            || !self.state.busy.borrow_mut().insert(id.into())
        {
            return Err(ClientError::InvalidPayload(
                "This draft is already being sent.".into(),
            ));
        }
        let _busy = Busy(self.state.clone(), id.into());
        self.state.changed.invalidate();
        self.state
            .errors
            .borrow_mut()
            .remove(&Target::Draft(id.into()));
        if let Some(prior) = prior {
            let binding = self
                .runtime
                .bind_action(&key.environment, target.clone())
                .map_err(|_| ClientError::SessionChanged)?;
            self.discard_unstarted_draft(&binding, &target, &prior.message, &*selected)
                .await?;
            let changed = self.drafts.view(id).revision != revision;
            self.reserve_retry(id, false)?;
            if changed {
                return Err(ClientError::SessionChanged);
            }
            target = self.draft_target(id).ok_or(ClientError::SessionChanged)?;
            revision = self.drafts.view(id).revision;
        }
        self.state.setups.borrow_mut().remove(id);
        let key = target.key.clone();
        let document = self.drafts.document();
        let saved = document.borrow().clone();
        let session = &saved["draftThreadsByThreadKey"][id];
        let project = self.project(&ProjectKey {
            environment: key.environment.clone(),
            project: crate::types::ProjectId(
                session["projectId"].as_str().unwrap_or_default().into(),
            ),
        })?;
        let config = self
            .runtime
            .store()
            .snapshot()
            .environments
            .get(&key.environment)
            .and_then(|e| e.config.clone())
            .ok_or(ClientError::Disconnected)?;
        let settings = policy::settings(
            &config,
            &project,
            &saved["draftsByThreadKey"][id],
            session,
            self.platform.now_epoch_ms(),
        )?;
        let attachments = self
            .drafts
            .attachments(&ComposerTarget::Draft {
                draft_id: id.into(),
                environment_id: Some(key.environment.clone()),
            })?
            .draft_attachments()?;
        // The new thread's editor is never in rich mode.
        let context = crate::thread_views::composer::context_records::outgoing_message_context(
            &saved["draftsByThreadKey"][id],
            &authority.prompt,
            false,
            &attachments,
        )?;
        let send = self
            .runtime
            .messages(&key.environment)
            .ok_or(ClientError::Disconnected)?;
        let mut changes = self.changes().fuse();
        let creation = self.drafts.creation(
            QueuedCreation {
                project_id: project.project.id,
                project_title: Some(project.project.title.0),
                project_cwd: Some(project.project.workspace_root.0),
                workspace_mode: if session["worktreePath"]
                    .as_str()
                    .is_some_and(|path| !path.is_empty())
                {
                    t3_contracts::environment::ThreadEnvMode::Local
                } else {
                    serde_json::from_value(session["envMode"].clone())
                        .unwrap_or(t3_contracts::environment::ThreadEnvMode::Local)
                },
                branch: session["branch"].as_str().map(str::to_owned),
                worktree_path: session["worktreePath"].as_str().map(str::to_owned),
                start_from_origin: session["startFromOrigin"].as_bool(),
                pull_request_reference: session["checkoutPullRequest"]["reference"]
                    .as_str()
                    .map(str::to_owned),
                checkout_pull_request_url: None,
            },
            web_sessions::checkout_pull_request_url(session).map(str::to_owned),
        )?;
        if self.drafts.view(id).revision != revision {
            return Err(ClientError::Cancelled);
        }
        let preparing = !project.is_scratch
            && creation.workspace_mode == t3_contracts::environment::ThreadEnvMode::Worktree
            && creation.pull_request_reference.is_none();
        let binding = if preparing {
            Some(
                self.runtime
                    .bind_action(&key.environment, target.clone())
                    .map_err(|_| ClientError::SessionChanged)?,
            )
        } else {
            local_binding
        };
        let scoped = if binding.is_some() {
            let message = MessageId(operations::allocate_command_id(&self.platform, None)?.0);
            self.save_draft_submission(&target, message.clone(), false)?;
            Some(ScopedSubmission {
                service: self.clone(),
                send: &send,
                target: target.clone(),
                message,
            })
        } else {
            None
        };
        let setup = binding.as_ref().filter(|_| preparing).map(|binding| {
            let setup = Rc::new(DraftSetup {
                target: target.clone(),
                binding: binding.clone(),
                selected: selected.clone(),
                snapshot: RefCell::default(),
                cancellation: Cell::new(Cancellation::Idle),
            });
            self.state
                .setups
                .borrow_mut()
                .insert(id.into(), setup.clone());
            setup
        });
        let mut frames = if let Some(setup) = &setup {
            let endpoint = self.setup_endpoint(setup)?;
            setup.frames(&endpoint)
        } else {
            futures::stream::pending().boxed_local()
        }
        .fuse();
        let send_guard = binding.as_ref().map(|binding| {
            let service = self.clone();
            let binding = binding.clone();
            let selected = selected.clone();
            let id = id.to_owned();
            Rc::new(move || {
                selected()
                    && binding
                        .check(&service.runtime, service.draft_target(&id).as_ref())
                        .is_ok()
            }) as Rc<dyn Fn() -> bool>
        });
        let options = SendOptions {
            attachments,
            context,
            settings: Some(settings),
            creation: Some(creation),
            dispatch_mode: Some(match mode {
                ComposerDispatchMode::Auto | ComposerDispatchMode::Start => DispatchMode::Auto,
                ComposerDispatchMode::Queue => DispatchMode::Queue,
                ComposerDispatchMode::Steer => DispatchMode::Steer,
                ComposerDispatchMode::Restart => DispatchMode::Restart,
            }),
            ..Default::default()
        };
        let text = authority.prompt.to_string();
        let message = if let (Some(guard), Some(scoped)) = (&send_guard, &scoped) {
            self.drafts.flush().await?;
            if !self.composer_matches(id, &saved["draftsByThreadKey"][id]) {
                return Err(ClientError::SessionChanged);
            }
            send.submit_scoped_draft(&key, text, options, scoped.message.clone(), guard.clone())
                .await?
        } else {
            let message = send.submit(&key, text, options).await?;
            self.drafts.clear_revision(id, revision)?;
            self.ensure_submission_target(id, session)?;
            let id_owned = id.to_owned();
            self.drafts.update(Box::new(move |doc| {
                web_drafts::mark_promoting(doc, &id_owned, None);
                Ok(())
            }))?;
            message
        };
        loop {
            if let Some(binding) = &binding {
                let current = self.draft_target(id);
                if !selected() || binding.check(&self.runtime, current.as_ref()).is_err() {
                    return Err(send.interrupted_draft_send(&message));
                }
            } else {
                self.ensure_submission_target(id, session)?;
            }
            let send_state = send.state(&message);
            if let Some(SendState::Restored { draft_key, reason }) = send_state {
                if scoped.is_some() {
                    send.dismiss_message(&message);
                    return Err(if reason == ClientError::SessionChanged.to_string() {
                        ClientError::SessionChanged
                    } else {
                        ClientError::Rejected {
                            message: reason,
                            detail: None,
                        }
                    });
                }
                let id = id.to_owned();
                let session = session.clone();
                let original = saved["draftsByThreadKey"][&id].clone();
                self.drafts.update(Box::new(move |doc| {
                    web_drafts::mark_promoting(doc, &id, Some(&Value::Null));
                    if !web_has_user_content(&doc["draftsByThreadKey"][&id]) {
                        doc["draftsByThreadKey"][&id] = doc["draftsByThreadKey"]
                            .get(&draft_key)
                            .cloned()
                            .unwrap_or(original);
                    } else if doc["draftThreadsByThreadKey"].get(&draft_key).is_none() {
                        let mut recovery = session;
                        recovery["promotedTo"] = Value::Null;
                        doc["draftThreadsByThreadKey"][&draft_key] = recovery;
                    }
                    Ok(())
                }))?;
                self.drafts.flush().await?;
                send.dismiss_message(&message);
                return Err(ClientError::Rejected {
                    message: reason,
                    detail: None,
                });
            }
            if binding.is_some() && matches!(send_state, Some(SendState::AwaitingConfirmation)) {
                return Err(ClientError::DeliveryUnknown);
            }
            let accepted = matches!(send_state, Some(SendState::Accepted { .. }));
            let mut ready = setup.is_none();
            if let Some(setup) = &setup {
                let snapshot = setup.snapshot.borrow().clone();
                if let Some(snapshot) = snapshot
                    .filter(|_| accepted && setup.cancellation.get() != Cancellation::Pending)
                {
                    ready = snapshot.phase == WorktreeSetupPhase::Done
                        || worktree_setup_agent_started(&snapshot);
                    if !ready && snapshot.phase != WorktreeSetupPhase::Running {
                        self.save_draft_submission(&target, message.clone(), true)?;
                        if snapshot.phase == WorktreeSetupPhase::Cancelled
                            && setup.cancellation.get()
                                == Cancellation::Cancelled(DraftSetupAction::WorkLocally)
                        {
                            let saved_draft = &saved["draftsByThreadKey"][id];
                            if !self.composer_matches(id, saved_draft) {
                                return Err(ClientError::SessionChanged);
                            }
                            self.discard_unstarted_draft(
                                &setup.binding,
                                &target,
                                &message,
                                &*selected,
                            )
                            .await?;
                            let unchanged = self.composer_matches(id, saved_draft);
                            self.reserve_retry(id, true)?;
                            if !unchanged {
                                return Err(ClientError::SessionChanged);
                            }
                            self.state.setups.borrow_mut().remove(id);
                            let target =
                                self.draft_target(id).ok_or(ClientError::SessionChanged)?;
                            let local = self
                                .runtime
                                .bind_action(&key.environment, target)
                                .map_err(|_| ClientError::SessionChanged)?;
                            return Ok(Submission::WorkLocally(local));
                        }
                        return Err(ClientError::Rejected {
                            message: snapshot.error.clone().unwrap_or_else(|| {
                                match snapshot.phase {
                                    WorktreeSetupPhase::Cancelled => {
                                        "Worktree setup cancelled".into()
                                    }
                                    _ => "Worktree setup failed".into(),
                                }
                            }),
                            detail: None,
                        });
                    }
                }
                if frames.is_terminated() && !ready {
                    return Err(ClientError::DeliveryUnknown);
                }
            }
            if ready
                && accepted
                && self
                    .shell(&key)
                    .as_ref()
                    .is_some_and(|s| web_drafts::promotion_ready(Some(s), false))
            {
                self.state.setups.borrow_mut().remove(id);
                if scoped.is_some() && self.composer_matches(id, &saved["draftsByThreadKey"][id]) {
                    self.drafts
                        .clear_revision(id, self.drafts.view(id).revision)?;
                }
                let id = id.to_owned();
                self.drafts.update(Box::new(move |doc| {
                    web_drafts::mark_promoting(doc, &id, None);
                    web_drafts::finalize_promotion(doc, &id);
                    Ok(())
                }))?;
                self.drafts.flush().await?;
                return Ok(Submission::Promoted(key));
            }
            futures::select_biased! {
                frame = frames.next() => match frame {
                    Some(Ok(frame)) => {
                        if let Some(setup) = &setup {
                            self.receive_setup(setup, frame);
                        }
                    }
                    Some(Err(_)) => return Err(ClientError::DeliveryUnknown),
                    None => {}
                },
                change = changes.next() => if change.is_none() {
                    return Err(ClientError::Disconnected);
                },
            }
        }
    }

    fn composer_matches(&self, id: &str, saved: &Value) -> bool {
        self.drafts.document().borrow()["draftsByThreadKey"][id] == *saved
    }

    pub(super) fn draft_submission(&self, target: &DraftTarget) -> Option<DraftSubmission> {
        let document = self.drafts.document();
        let doc = document.borrow();
        let submission =
            DraftSubmission::read(&doc["draftThreadsByThreadKey"][&target.id], target)?;
        let send = self.runtime.messages(&target.key.environment);
        // An outbox recovery may confirm an unsent request after the screen has left.
        if matches!(
            send.as_ref()
                .and_then(|send| send.state(&submission.message)),
            Some(SendState::Restored { .. })
        ) {
            return None;
        }
        Some(submission)
    }

    fn save_draft_submission(
        &self,
        target: &DraftTarget,
        message: MessageId,
        settled: bool,
    ) -> Result<(), ClientError> {
        let marker = serde_json::to_value(DraftSubmission {
            key: target.key.clone(),
            project: target.project.project.clone(),
            message,
            settled,
        })?;
        let id = target.id.clone();
        self.drafts.update(Box::new(move |doc| {
            web_drafts::mark_promoting(doc, &id, Some(&Value::Null));
            doc["draftThreadsByThreadKey"][id][DRAFT_SUBMISSION] = marker;
            Ok(())
        }))?;
        Ok(())
    }

    async fn discard_unstarted_draft(
        &self,
        binding: &DraftBinding,
        target: &DraftTarget,
        message: &MessageId,
        selected: &dyn Fn() -> bool,
    ) -> Result<(), ClientError> {
        if !selected() {
            return Err(ClientError::SessionChanged);
        }
        let endpoint = binding.endpoint(&self.runtime, self.draft_target(&target.id).as_ref())?;
        let command = OrchestrationV2Command::ThreadDelete(Box::new(
            t3_contracts::orchestration_v2::CommandThreadDelete {
                command_id: crate::types::CommandId(format!("{}:discard-draft", message.0)),
                thread_id: target.key.thread.clone(),
                only_if_unused: Some(Some(true)),
                only_if_unstarted_message_id: Some(message.clone()),
            },
        ));
        let reply = endpoint
            .command::<WsOrchestrationV2DispatchCommandRpc>(command)
            .await
            .map_err(setup_rpc_error)?;
        if reply.discarded_unstarted_draft != Some(true) {
            return Err(ClientError::DeliveryUnknown);
        }
        if !selected() {
            return Err(ClientError::SessionChanged);
        }
        binding.check(&self.runtime, self.draft_target(&target.id).as_ref())
    }

    fn reserve_retry(&self, id: &str, local: bool) -> Result<(), ClientError> {
        let thread = operations::allocate_command_id(&self.platform, None)?;
        let id = id.to_owned();
        self.drafts.update(Box::new(move |doc| {
            let session = &mut doc["draftThreadsByThreadKey"][&id];
            session["threadId"] = json!(thread);
            if let Some(session) = session.as_object_mut() {
                session.remove(DRAFT_SUBMISSION);
            }
            if local {
                session["envMode"] = json!("local");
                session["startFromOrigin"] = json!(false);
                // The selected base belongs to the abandoned checkout. Root launch resolves
                // the branch currently checked out in the local project.
                session["branch"] = Value::Null;
            }
            Ok(())
        }))?;
        Ok(())
    }
}
