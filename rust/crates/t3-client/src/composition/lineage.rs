//! Thread Details actions use the session that supplied the row, including the destination
//! session for a delegated parent. A side-chat message makes one delivery attempt.
use super::ClientRuntime;
use crate::thread_views::{
    tag_filter::{FilterEnvironment, hidden_keys},
    threads::{
        execution::work_active,
        subagent_runtime::{RuntimeSubagent, RuntimeSubagentKind, projected_subagents_to_runtime},
    },
};
use crate::{
    ClientError,
    operations::{
        InterruptInput, InterruptPlan, allocate_command_id, derive_thread_title_seed,
        interrupt_plan,
    },
    platform::Platform,
    rpc::{RpcCallError, RpcEndpoint, SessionEndpoint},
    services::sessions::SessionBoundAction,
    thread_views::{
        composer::{
            attachment_intake::{AttachmentSession, SideChatSendLease},
            context_records::outgoing_message_context,
            delivery_policy::ThreadSettings,
            send_commands::remap_draft_attachments,
            send_policy::composer_block_reason,
            submission::validate_provider_prompt,
            target::ComposerTarget,
            web_models,
        },
        outbox::DraftAttachment,
        relationships as graph,
        threads::workflows,
    },
    types::{Generation, SyncStatus, ThreadId, ThreadKey},
};
use futures::{
    FutureExt, StreamExt,
    future::{Either, select},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};
use t3_contracts::{
    base_schemas::{MessageId, NodeId, RunId},
    chat_attachment::ChatAttachment,
    composer_context::OrchestrationMessageContext,
    model_selection::ModelSelection,
    orchestration_v2::*,
    orchestration_v2_id_table::IdOrIndex,
    provider_policy::RuntimeMode,
    rpc::{
        WsOrchestrationV2DispatchCommandRpc, WsOrchestrationV2GetThreadProjectionRpc,
        WsOrchestrationV2GetThreadTitlesRpc, WsOrchestrationV2StopWorkflowRpc,
    },
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundThread {
    pub key: ThreadKey,
    binding: SessionBoundAction<ThreadKey>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Relation {
    Parent,
    Fork,
    SideChat,
    Agent,
    ParentAgent,
    Transfer,
    RemoteAgent,
    DelegatedFrom,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelatedThread {
    pub target: ThreadKey,
    pub title: String,
    pub kind: Relation,
    pub status: Option<&'static str>,
    pub previous: bool,
    pub machine: Option<String>,
    pub lookup: bool,
    pub driver: Option<String>,
    pub agent: Option<NodeId>,
    pub stop: Option<LineageStop>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineageStop {
    agent: NodeId,
    child: ThreadId,
    run: Option<RunId>,
    child_run: Option<RunId>,
    child_latest_run: Option<RunId>,
    app_owned: bool,
    workflow: bool,
}

impl LineageStop {
    pub fn is_workflow(&self) -> bool {
        self.workflow
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Lineage {
    pub rows: Vec<RelatedThread>,
    pub agents: Vec<RuntimeSubagent>,
    pub merge_target: Option<ThreadId>,
    pub merge: Option<(ThreadId, RunId)>,
    pub can_detach: bool,
}

/// An immutable submission from one side-chat draft. The pane can accept new text while it runs.
pub struct SideChatSubmission {
    chat: BoundThread,
    text: String,
    model: ModelSelection,
    mode: RuntimeMode,
    set_mode: bool,
    session: AttachmentSession,
    attachments: Vec<DraftAttachment>,
    context: Option<OrchestrationMessageContext>,
    lease: SideChatSendLease,
}

pub struct SideChatSendError {
    pub error: ClientError,
    pub message_may_have_been_sent: bool,
}
impl From<ClientError> for SideChatSendError {
    fn from(error: ClientError) -> Self {
        Self {
            error,
            message_may_have_been_sent: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideChatModes {
    pub selected: RuntimeMode,
    pub options: Vec<(RuntimeMode, Option<String>)>,
}

impl BoundThread {
    pub fn capture<P: Platform + Clone + 'static>(
        client: &ClientRuntime<P>,
        key: ThreadKey,
    ) -> Option<Self> {
        Some(Self {
            binding: client.bind_action(&key.environment, key.clone()).ok()?,
            key,
        })
    }

    pub fn current<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
        selected: Option<&ThreadKey>,
    ) -> bool {
        self.binding.check(client, selected).is_ok()
    }

    fn accepts_frame<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
        session: Generation,
        status: SyncStatus,
    ) -> bool {
        self.current(client, Some(&self.key))
            && session == self.binding.generation()
            && status == SyncStatus::Live
    }

    pub fn main_idle<P: Platform + Clone + 'static>(&self, client: &ClientRuntime<P>) -> bool {
        self.shell(client)
            .and_then(|s| {
                s.threads
                    .iter()
                    .find(|t| t.id == self.key.thread)
                    .map(|t| t.status.clone())
            })
            .is_some_and(|status| {
                !matches!(
                    status,
                    OrchestrationV2ShellThreadStatus::Queued
                        | OrchestrationV2ShellThreadStatus::Preparing
                        | OrchestrationV2ShellThreadStatus::Starting
                        | OrchestrationV2ShellThreadStatus::Running
                        | OrchestrationV2ShellThreadStatus::Waiting
                )
            })
    }

    pub fn projection<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
    ) -> Option<Rc<OrchestrationV2ThreadProjection>> {
        let snapshot = client.store().snapshot();
        let state = snapshot
            .environments
            .get(&self.key.environment)?
            .threads
            .get(&self.key.thread)?;
        self.accepts_frame(client, state.session, state.status)
            .then(|| state.projection.clone())
            .flatten()
    }

    fn shell<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
    ) -> Option<Rc<OrchestrationV2ShellSnapshot>> {
        let snapshot = client.store().snapshot();
        let state = &snapshot.environments.get(&self.key.environment)?.shell;
        self.accepts_frame(client, state.session, state.status)
            .then(|| state.snapshot.clone())
            .flatten()
    }

    pub fn title<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
    ) -> Option<String> {
        self.shell(client)?
            .threads
            .iter()
            .find(|row| row.id == self.key.thread)
            .map(|row| row.title.clone())
    }

    pub fn side_chat<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
        child: &ThreadId,
    ) -> Option<BoundThread> {
        self.shell(client)?.threads.iter().find(|row| {
            &row.id == child
                && row.lineage.side_chat == Some(Some(true))
                && row.lineage.parent_thread_id.as_ref() == Some(&self.key.thread)
        })?;
        Self::capture(
            client,
            ThreadKey {
                environment: self.key.environment.clone(),
                thread: child.clone(),
            },
        )
    }

    pub fn lineage<P: Platform + Clone + 'static>(&self, client: &ClientRuntime<P>) -> Lineage {
        let Some(shell) = self.shell(client) else {
            return Lineage::default();
        };
        let projection = self.projection(client);
        let (hidden, hiding) = hidden_threads(client);
        lineage_filtered(&self.key, &shell, projection.as_deref(), &hidden, hiding)
    }

    /// The projected provider and model data for the exact record represented by a lineage row.
    pub fn lineage_agent<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
        id: &NodeId,
    ) -> Option<OrchestrationV2Subagent> {
        let projection = self.projection(client)?;
        projection
            .subagents
            .iter()
            .rfind(|agent| matches!(&agent.id, IdOrIndex::Id(agent_id) if agent_id == id))
            .cloned()
    }

    pub async fn titles<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
        ids: Vec<ThreadId>,
    ) -> Result<OrchestrationV2ThreadTitles, ClientError> {
        let endpoint = self.binding.endpoint(client, Some(&self.key))?;
        let titles = endpoint
            .call::<WsOrchestrationV2GetThreadTitlesRpc>(OrchestrationV2GetThreadTitlesInput {
                thread_ids: ids,
            })
            .await;
        self.binding.check(client, Some(&self.key))?;
        titles
    }

    async fn dispatch<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
        selected: Option<&ThreadKey>,
        mut command: Value,
    ) -> Result<(), ClientError> {
        let endpoint: SessionEndpoint = self.binding.endpoint(client, selected)?;
        command["commandId"] = json!(allocate_command_id(&client.inner.platform, None)?);
        endpoint
            .command::<WsOrchestrationV2DispatchCommandRpc>(serde_json::from_value(command)?)
            .await
            .map_err(delivery)?;
        Ok(())
    }

    pub fn fork_unavailable<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
    ) -> Option<&'static str> {
        let Some(shell) = self.shell(client) else {
            return Some("Side chats are not ready yet. Try again in a moment.");
        };
        let Some(parent) = shell.threads.iter().find(|row| row.id == self.key.thread) else {
            return Some("Side chats are not ready yet. Try again in a moment.");
        };
        if parent.lineage.side_chat == Some(Some(true)) {
            return Some("Side chats cannot start side chats.");
        }
        if parent
            .delegated_from
            .as_ref()
            .and_then(Option::as_ref)
            .is_some()
            || self.projection(client).is_some_and(|p| {
                p.thread
                    .delegated_from
                    .as_ref()
                    .and_then(Option::as_ref)
                    .is_some()
            })
            || parent.lineage.relationship_to_parent
                == Some(AppThreadLineageRelationshipToParent::Subagent)
        {
            return Some("Subagent threads cannot start side chats.");
        }
        if !self.can_operate(client) {
            return Some("This connection cannot change threads.");
        }
        let state = client.store().snapshot();
        let Some(config) = state
            .environments
            .get(&self.key.environment)
            .and_then(|e| e.config.as_ref())
        else {
            return Some("Side chats are not ready yet. Try again in a moment.");
        };
        if config.environment.capabilities.side_chats != Some(true) {
            return Some("Update this environment's T3 Code server to use side chats.");
        }
        let pending = parent.worktree_path.is_none()
            && self.projection(client).is_some_and(|p| {
                crate::thread_views::threads::execution::latest_executed_run(&p.runs, &|time| {
                    crate::time::epoch_ms(&time.0).unwrap_or_default()
                })
                .is_some_and(|run| {
                    matches!(
                        run.status,
                        OrchestrationV2RunStatus::Preparing
                            | OrchestrationV2RunStatus::Failed
                            | OrchestrationV2RunStatus::Interrupted
                    ) && matches!(
                        run.workspace_preparation,
                        Some(Some(
                            OrchestrationV2ThreadLaunchWorkspaceStrategy::Worktree(_)
                        ))
                    )
                })
            });
        pending.then_some("Available once the thread's worktree is set up.")
    }

    pub fn can_operate<P: Platform + Clone + 'static>(&self, client: &ClientRuntime<P>) -> bool {
        self.binding
            .endpoint(client, Some(&self.key))
            .is_ok_and(|e| {
                e.grants_scope(t3_contracts::auth::AuthEnvironmentScope::OrchestrationOperate)
                    == Some(true)
            })
    }

    fn message_model<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
        thread_model: &t3_contracts::model_selection::ModelSelection,
    ) -> t3_contracts::model_selection::ModelSelection {
        let composer = client.composer_models(&self.key).snapshot();
        if composer.selection.model.is_empty() {
            thread_model.clone()
        } else {
            composer.selection.clone()
        }
    }

    pub async fn start_side_chat<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
        selected: impl Fn() -> Option<ThreadKey>,
        prompt: &str,
    ) -> Result<ThreadId, ClientError> {
        self.binding.check(client, selected().as_ref())?;
        if let Some(reason) = self.fork_unavailable(client) {
            return Err(ClientError::Unsupported(reason));
        }
        let shell = self.shell(client).ok_or(ClientError::SessionChanged)?;
        let parent = shell
            .threads
            .iter()
            .find(|t| t.id == self.key.thread)
            .ok_or(ClientError::SessionChanged)?;
        let drafts = client.composer_drafts();
        let draft_key = drafts.thread_draft_key(&self.key);
        let mode = serde_json::from_value(
            drafts.document().borrow()["draftsByThreadKey"][draft_key]["runtimeMode"].clone(),
        )
        .unwrap_or(parent.runtime_mode);
        let model = self.message_model(client, &parent.model_selection);
        let target = ThreadId(allocate_command_id(&client.inner.platform, None)?.0);
        let mut changes = client.store().subscribe_environment(&self.key.environment);
        let fork = json!({
            "type": "thread.fork",
            "createdBy": "user",
            "creationSource": client.creation_source(),
            "sourceThreadId": self.key.thread,
            "targetThreadId": target,
            "sourcePoint": {"type": "latest_stable"},
            "sideChat": true,
            "title": "Side chat",
        });
        self.dispatch(client, selected().as_ref(), fork).await?;
        let finish = async {
            let wait = async {
                loop {
                    self.binding.check(client, selected().as_ref())?;
                    if let Some(chat) = self.side_chat(client, &target) {
                        return Ok::<_, ClientError>(chat);
                    }
                    changes.next().await.ok_or(ClientError::SessionChanged)?;
                }
            };
            let child = match select(wait.boxed_local(), client.inner.platform.sleep(5000)).await {
                Either::Left((chat, _)) => chat?,
                Either::Right(_) => {
                    return Err(ClientError::Unsupported(
                        "The side chat was created, but it did not reach this client.",
                    ));
                }
            };
            let shell = self.shell(client).ok_or(ClientError::SessionChanged)?;
            let row = shell
                .threads
                .iter()
                .find(|r| r.id == child.key.thread)
                .ok_or(ClientError::SessionChanged)?;
            if row.runtime_mode != mode {
                self.dispatch(
                    client,
                    selected().as_ref(),
                    json!({"type":"thread.runtime-mode.set","threadId":target,"runtimeMode":mode}),
                )
                .await
                .map_err(|error| match error {
                    // Even a lost mode acknowledgement precedes the first prompt write.
                    ClientError::DeliveryUnknown => {
                        ClientError::Unsupported("Could not set the side chat's permission mode.")
                    }
                    error => error,
                })?;
                self.binding.check(client, selected().as_ref())?;
                self.side_chat(client, &target)
                    .ok_or(ClientError::SessionChanged)?;
            }
            if !prompt.is_empty() {
                self.send_text(client, selected().as_ref(), &target, prompt, &model)
                    .await?;
            } else if row.model_selection != model {
                client
                    .composer_models(&child.key)
                    .seed_side_chat_model(&model)?;
            }
            Ok(())
        }
        .await;
        if let Err(error) = finish {
            // This UUID belongs to this fork attempt. Cleanup follows the original session,
            // even after navigation. The server atomically preserves a child that was used.
            // Like the web client, discard is best effort and is never replayed on reconnect.
            let origin = self.clone();
            let runtime = client.clone();
            (client.inner.spawn)(
                async move {
                    let _ = origin
                        .dispatch(
                            &runtime,
                            Some(&origin.key),
                            json!({"type":"thread.delete","threadId":target,"onlyIfUnused":true}),
                        )
                        .await;
                }
                .boxed_local(),
            );
            return Err(error);
        }
        Ok(target)
    }

    pub fn side_chat_modes<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
    ) -> Option<SideChatModes> {
        let thread = &self.projection(client)?.thread;
        let snapshot = client.store().snapshot();
        let config = snapshot
            .environments
            .get(&self.key.environment)?
            .config
            .as_deref()?;
        let selection = self.message_model(client, &thread.model_selection);
        let supported = config
            .providers
            .0
            .iter()
            .find(|provider| provider.instance_id == selection.instance_id)
            .and_then(|provider| provider.supported_runtime_modes.as_ref()?.as_ref())
            .filter(|modes| !modes.0.is_empty());
        let drafts = client.composer_drafts();
        let key = drafts.thread_draft_key(&self.key);
        let mode = serde_json::from_value(
            drafts.document().borrow()["draftsByThreadKey"][&key]["runtimeMode"].clone(),
        )
        .unwrap_or(thread.runtime_mode);
        let options: Vec<_> = SIDE_CHAT_MODES
            .into_iter()
            .filter(|mode| supported.is_none_or(|modes| modes.0.contains(mode)))
            .map(|mode| (mode, side_chat_mode_denial(config, mode)))
            .collect();
        let selected = if options.iter().any(|(option, _)| *option == mode) {
            mode
        } else {
            options.first().map_or(mode, |(option, _)| *option)
        };
        Some(SideChatModes { selected, options })
    }

    pub fn set_side_chat_mode<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
        selected: Option<&ThreadKey>,
        chat: &BoundThread,
        mode: RuntimeMode,
    ) -> Result<(), ClientError> {
        self.check_side_chat(client, selected, chat)?;
        let modes = chat
            .side_chat_modes(client)
            .ok_or(ClientError::SessionChanged)?;
        if !self.can_operate(client) {
            return Err(ClientError::SessionChanged);
        }
        match modes.options.iter().find(|(option, _)| *option == mode) {
            Some((_, None)) => {}
            Some((_, Some(reason))) => return Err(ClientError::InvalidPayload(reason.clone())),
            None => return Err(ClientError::SessionChanged),
        }
        if mode != modes.selected {
            let drafts = client.composer_drafts();
            let key = drafts.thread_draft_key(&chat.key);
            drafts.update(|document| {
                web_models::set_runtime_mode(document, &key, Some(mode));
                Ok(())
            })?;
        }
        Ok(())
    }

    pub fn check_side_chat<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
        selected: Option<&ThreadKey>,
        chat: &BoundThread,
    ) -> Result<(), ClientError> {
        self.binding.check(client, selected)?;
        if self.side_chat(client, &chat.key.thread).as_ref() != Some(chat) {
            return Err(ClientError::SessionChanged);
        }
        Ok(())
    }

    pub fn prepare_side_message<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
        selected: Option<&ThreadKey>,
        chat: BoundThread,
        text: String,
    ) -> Result<SideChatSubmission, ClientError> {
        self.check_side_chat(client, selected, &chat)?;
        let projection = chat.projection(client).ok_or(ClientError::SessionChanged)?;
        let session = client.composer_attachments(&ComposerTarget::Thread(chat.key.clone()))?;
        let attachments = session.draft_attachments()?;
        if text.is_empty() && attachments.is_empty() {
            return Err(ClientError::Cancelled);
        }
        let modes = chat
            .side_chat_modes(client)
            .ok_or(ClientError::SessionChanged)?;
        let mode = modes.selected;
        validate_provider_prompt(&text)?;
        let model = chat.message_model(client, &projection.thread.model_selection);
        let snapshot = client.store().snapshot();
        let config = snapshot
            .environments
            .get(&chat.key.environment)
            .and_then(|environment| environment.config.as_deref())
            .ok_or(ClientError::SessionChanged)?;
        let project = match &projection.thread.project_id {
            IdOrIndex::Id(id) => Some(id),
            IdOrIndex::Index(_) => None,
        };
        let settings = ThreadSettings {
            model_selection: model.clone(),
            runtime_mode: mode,
            interaction_mode: projection.thread.interaction_mode,
        };
        if let Some(message) = composer_block_reason(config, project, &attachments, &settings) {
            return Err(ClientError::Rejected {
                message,
                detail: None,
            });
        }
        let context = outgoing_message_context(&session.draft(), &text, false, &attachments)?;
        let lease = session.reserve_side_chat_send()?;
        Ok(SideChatSubmission {
            chat,
            text,
            model,
            mode,
            set_mode: mode != projection.thread.runtime_mode,
            session,
            attachments,
            context,
            lease,
        })
    }

    pub async fn send_side_submission<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
        selected: impl Fn() -> Option<ThreadKey>,
        message: SideChatSubmission,
    ) -> Result<(), SideChatSendError> {
        let thread = &message.chat.key.thread;
        let check = || self.check_side_chat(client, selected().as_ref(), &message.chat);
        check()?;
        if message.set_mode {
            self.dispatch(client, selected().as_ref(), json!({
                "type":"thread.runtime-mode.set", "threadId": thread, "runtimeMode": message.mode,
            })).await?;
            check()?;
        }
        let id = MessageId(allocate_command_id(&client.inner.platform, None)?.0);
        let attachments = if message.attachments.is_empty() {
            Vec::new()
        } else {
            let endpoint = self.binding.endpoint(client, selected().as_ref())?;
            let service = client
                .messages(&self.key.environment)
                .ok_or(ClientError::SessionChanged)?;
            let result = service
                .materialize_attachments(
                    thread,
                    &id,
                    &message.attachments,
                    self.binding.generation(),
                    &endpoint,
                )
                .await;
            check()?;
            result?
        };
        let mut command = side_message_command(
            client,
            thread,
            &id,
            &message.text,
            &message.model,
            &attachments,
        );
        if let Some(mut context) = message.context {
            remap_draft_attachments(&mut context, &message.attachments, &attachments);
            command["context"] = json!(context);
        }
        let result = self.dispatch(client, selected().as_ref(), command).await;
        let uncertain = matches!(result, Err(ClientError::DeliveryUnknown));
        if result.is_ok() || uncertain {
            let ids = message
                .attachments
                .iter()
                .map(|attachment| attachment.id().to_owned())
                .collect::<Vec<_>>();
            message.session.consume_submitted(&ids);
        }
        drop(message.lease);
        result.map_err(|error| SideChatSendError {
            error,
            message_may_have_been_sent: uncertain,
        })
    }

    pub async fn send_side_message<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
        selected: Option<&ThreadKey>,
        child: &ThreadId,
        text: &str,
    ) -> Result<(), ClientError> {
        let chat = self
            .side_chat(client, child)
            .ok_or(ClientError::SessionChanged)?;
        let projection = chat.projection(client).ok_or(ClientError::SessionChanged)?;
        let model = chat.message_model(client, &projection.thread.model_selection);
        self.send_text(client, selected, child, text, &model).await
    }

    async fn send_text<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
        selected: Option<&ThreadKey>,
        child: &ThreadId,
        text: &str,
        model: &t3_contracts::model_selection::ModelSelection,
    ) -> Result<(), ClientError> {
        let id = MessageId(allocate_command_id(&client.inner.platform, None)?.0);
        self.dispatch(
            client,
            selected,
            side_message_command(client, child, &id, text, model, &[]),
        )
        .await
    }

    pub fn interruptible_run<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
    ) -> Option<RunId> {
        let projection = self.projection(client)?;
        let runtime = crate::thread_views::threads::execution::derive_thread_structure_runtime(
            &projection,
            &|time| crate::time::epoch_ms(&time.0).unwrap_or_default(),
        )?;
        match runtime.active_run_id? {
            IdOrIndex::Id(id) => Some(id),
            IdOrIndex::Index(_) => None,
        }
    }

    pub async fn stop_side_chat<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
        selected: Option<&ThreadKey>,
        child: &ThreadId,
        run: &RunId,
    ) -> Result<(), ClientError> {
        let chat = self
            .side_chat(client, child)
            .ok_or(ClientError::SessionChanged)?;
        if chat.interruptible_run(client).as_ref() != Some(run) {
            return Err(ClientError::SessionChanged);
        }
        self.dispatch(
            client,
            selected,
            json!({"type":"run.interrupt","threadId":child,"runId":run,"holdQueue":true}),
        )
        .await
    }

    pub async fn stop_lineage<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
        selected: impl Fn() -> Option<ThreadKey>,
        stop: &LineageStop,
    ) -> Result<(), ClientError> {
        self.binding.check(client, selected().as_ref())?;
        if !self
            .lineage(client)
            .rows
            .iter()
            .any(|row| row.stop.as_ref() == Some(stop))
        {
            return Err(ClientError::SessionChanged);
        }
        if stop.workflow {
            return self
                .binding
                .endpoint(client, selected().as_ref())?
                .command::<WsOrchestrationV2StopWorkflowRpc>(OrchestrationV2StopWorkflowInput {
                    thread_id: self.key.thread.clone(),
                    subagent_id: stop.agent.clone(),
                })
                .await
                .map_err(delivery);
        }
        let parent_result = if let Some(run) = &stop.run {
            self.dispatch(
                client,
                selected().as_ref(),
                json!({"type":"subagent.stop","threadId":self.key.thread,"runId":run,"subagentId":stop.agent}),
            ).await
        } else {
            Ok(())
        };
        if !stop.app_owned {
            return parent_result;
        }
        // Older servers can definitively refuse the parent command. Its child can still stop.
        // Any uncertain parent write ends the attempt without sending a second command.
        if !matches!(parent_result, Ok(()) | Err(ClientError::Rejected { .. })) {
            return parent_result;
        }
        let child_still_current = || {
            self.binding.check(client, selected().as_ref())?;
            let shell = self.shell(client).ok_or(ClientError::SessionChanged)?;
            let current = child_active_run(&shell, &stop.child);
            if stop.child_run.is_some() && current.is_none() {
                return Ok(false);
            }
            if current != stop.child_run.as_ref() {
                return Err(ClientError::SessionChanged);
            }
            let latest_run = shell
                .threads
                .iter()
                .find(|row| row.id == stop.child)
                .and_then(|row| row.latest_run_id.as_ref());
            if latest_run != stop.child_latest_run.as_ref() {
                return Err(ClientError::SessionChanged);
            }
            Ok(true)
        };
        if !child_still_current()? {
            return parent_result;
        }
        let snapshot = client.store().snapshot();
        let supports_thread_stop = snapshot
            .environments
            .get(&self.key.environment)
            .and_then(|environment| environment.config.as_deref())
            .is_some_and(|config| config.environment.capabilities.thread_stop == Some(true));
        let input = InterruptInput {
            command_id: allocate_command_id(&client.inner.platform, None)?,
            thread_id: stop.child.clone(),
            // TS routes to thread.stop when the capability is advertised. On legacy servers
            // a shell run lets us use the exact captured run without reading a projection.
            run_id: (!supports_thread_stop)
                .then(|| stop.child_run.clone())
                .flatten(),
            subagent_id: None,
            legacy_turn_id: None,
        };
        let mut projections = BTreeMap::new();
        let commands = match interrupt_plan(&input, supports_thread_stop, &projections)? {
            InterruptPlan::Ready(commands) => commands,
            InterruptPlan::NeedProjection(thread) => {
                let endpoint = self.binding.endpoint(client, selected().as_ref())?;
                let projection = endpoint
                    .call::<WsOrchestrationV2GetThreadProjectionRpc>(
                        OrchestrationV2GetThreadProjectionInput {
                            thread_id: thread.clone(),
                        },
                    )
                    .await;
                if !child_still_current()? {
                    return parent_result;
                }
                let projection = projection?;
                if projection.thread.id != IdOrIndex::Id(thread.clone()) {
                    return Err(ClientError::SessionChanged);
                }
                projections.insert(thread, Rc::new(projection));
                let InterruptPlan::Ready(commands) =
                    interrupt_plan(&input, supports_thread_stop, &projections)?
                else {
                    return Err(ClientError::SessionChanged);
                };
                commands
            }
        };
        if commands.is_empty() {
            return parent_result;
        }
        // Only the unwatch plan can have multiple writes. They target the captured links,
        // independently of later runs. Each write still requires the original selection and session.
        for planned in commands {
            self.binding
                .endpoint(client, selected().as_ref())?
                .command::<WsOrchestrationV2DispatchCommandRpc>(planned.command)
                .await
                .map_err(delivery)?;
        }
        Ok(())
    }

    pub async fn delete_side_chat<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
        selected: Option<&ThreadKey>,
        child: &ThreadId,
        unused: bool,
    ) -> Result<(), ClientError> {
        self.side_chat(client, child)
            .ok_or(ClientError::SessionChanged)?;
        self.dispatch(
            client,
            selected,
            json!({"type":"thread.delete","threadId":child,"onlyIfUnused":unused}),
        )
        .await
    }

    pub async fn merge<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
        selected: Option<&ThreadKey>,
        source: &BoundThread,
        target: &ThreadId,
        run: &RunId,
    ) -> Result<(), ClientError> {
        let projection = source
            .projection(client)
            .ok_or(ClientError::SessionChanged)?;
        if graph::merge_back_target(&projection) != Some(target)
            || workflows::resolve_latest_merge_back_run(&projection).map(|r| &r.id)
                != Some(&IdOrIndex::Id(run.clone()))
        {
            return Err(ClientError::SessionChanged);
        }
        let embedded = source != self;
        if embedded
            && (target != &self.key.thread
                || self.side_chat(client, &source.key.thread).as_ref() != Some(source)
                || !self.main_idle(client))
        {
            return Err(ClientError::SessionChanged);
        }
        let merge = json!({
            "type": "thread.merge_back",
            "sourceThreadId": source.key.thread,
            "targetThreadId": target,
            "sourcePoint": {"type": "run", "runId": run},
            "createdBy": "user",
            "creationSource": client.creation_source(),
        });
        self.dispatch(client, selected, merge).await
    }

    pub async fn detach<P: Platform + Clone + 'static>(
        &self,
        client: &ClientRuntime<P>,
        selected: impl Fn() -> Option<ThreadKey>,
    ) -> Result<(), ClientError> {
        let projection = self
            .projection(client)
            .filter(|p| workflows::can_detach_thread_provider_session(p))
            .ok_or(ClientError::SessionChanged)?;
        for session in &projection.provider_sessions {
            let detach = json!({
                "type": "provider-session.detach",
                "threadId": self.key.thread,
                "providerSessionId": session.id,
                "reason": "client-requested",
            });
            self.dispatch(client, selected().as_ref(), detach).await?;
        }
        Ok(())
    }
}

fn side_message_command<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
    thread: &ThreadId,
    id: &MessageId,
    text: &str,
    model: &ModelSelection,
    attachments: &[ChatAttachment],
) -> Value {
    json!({
        "type": "message.dispatch",
        "threadId": thread,
        "messageId": id,
        "text": text,
        "createdBy": "user",
        "creationSource": client.creation_source(),
        "attachments": attachments,
        "modelSelection": model,
        "titleSeed": derive_thread_title_seed(text, attachments, &[]),
        "deliveryIntent": "auto",
        "dispatchMode": {"type": "start_immediately"},
    })
}

const SIDE_CHAT_MODES: [RuntimeMode; 4] = [
    RuntimeMode::ApprovalRequired,
    RuntimeMode::AutoAcceptEdits,
    RuntimeMode::Auto,
    RuntimeMode::FullAccess,
];

fn side_chat_mode_denial(
    config: &t3_contracts::server::ServerConfig,
    mode: RuntimeMode,
) -> Option<String> {
    let policy = config.managed_policy.as_ref()?;
    let ceiling = policy.limits.as_ref()?.max_runtime_mode?;
    let rank = |mode| SIDE_CHAT_MODES.iter().position(|option| *option == mode);
    (rank(mode) > rank(ceiling)).then(|| {
        format!(
            "{} limits threads to {}.",
            policy.organization.0,
            crate::services::settings::models::runtime_mode_label(&ceiling),
        )
    })
}

pub(crate) fn delivery(error: RpcCallError) -> ClientError {
    match error {
        RpcCallError::NotSent(_) => ClientError::SessionChanged,
        RpcCallError::Rejected(_) => error.into_client_error(),
        _ => ClientError::DeliveryUnknown,
    }
}

fn hidden_threads<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
) -> (BTreeSet<ThreadKey>, bool) {
    let snapshot = client.store().snapshot();
    let tags: BTreeMap<_, _> = client
        .enabled_environments()
        .into_iter()
        .filter_map(|entry| {
            let config = snapshot.environments.get(&entry.id)?.config.as_deref()?;
            Some((
                entry.id,
                crate::services::settings::hidden_thread_tags(&config.settings)?,
            ))
        })
        .collect();
    if tags.is_empty() {
        return (BTreeSet::new(), false);
    }
    let live: Vec<_> = snapshot
        .environments
        .iter()
        .map(|(id, state)| FilterEnvironment {
            environment: id,
            threads: state
                .shell
                .snapshot
                .as_ref()
                .filter(|_| state.shell.status == SyncStatus::Live)
                .map_or_else(Vec::new, |shell| {
                    shell.threads.iter().map(Into::into).collect()
                }),
            hidden_tags: tags.get(id).map(Vec::as_slice),
        })
        .collect();
    let hidden = hidden_keys(&live, &BTreeSet::new(), &BTreeSet::new(), true);
    let loaded = live
        .iter()
        .flat_map(|environment| {
            environment.threads.iter().map(|thread| ThreadKey {
                environment: environment.environment.clone(),
                thread: thread.id.clone(),
            })
        })
        .collect();
    let archived: Vec<_> = snapshot
        .environments
        .iter()
        .map(|(id, state)| FilterEnvironment {
            environment: id,
            threads: state
                .shell
                .snapshot
                .as_ref()
                .filter(|_| state.shell.status == SyncStatus::Live)
                .map_or_else(Vec::new, |shell| {
                    shell.archived_threads.iter().map(Into::into).collect()
                }),
            hidden_tags: tags.get(id).map(Vec::as_slice),
        })
        .collect();
    let archived_hidden = hidden_keys(&archived, &hidden, &loaded, true);
    (hidden.union(&archived_hidden).cloned().collect(), true)
}

fn child_active_run<'a>(
    shell: &'a OrchestrationV2ShellSnapshot,
    child: &ThreadId,
) -> Option<&'a RunId> {
    shell
        .threads
        .iter()
        .find(|row| &row.id == child)?
        .active_run_id
        .as_ref()
}

fn refresh_child_agent(agent: &mut RuntimeSubagent, child: &OrchestrationV2ThreadShell) {
    use OrchestrationV2ShellThreadStatus as Shell;
    use OrchestrationV2TurnItemStatus as Status;
    use ThreadShellActivityRunStatus as Activity;

    if agent.kind == RuntimeSubagentKind::Workflow || work_active(&agent.status) {
        return;
    }
    let at = |date: &t3_contracts::wire::WireDateTime| crate::time::epoch_ms(&date.0);
    let activity = child.activity_run_status.as_ref().and_then(Option::as_ref);
    let since = agent
        .completed_at
        .as_ref()
        .or(agent.started_at.as_ref())
        .unwrap_or(&agent.updated_at);
    let requested = child
        .latest_run_requested_at
        .as_ref()
        .and_then(Option::as_ref);
    let newer_run = requested
        .and_then(at)
        .zip(at(since))
        .is_some_and(|(a, b)| a > b);
    let live = activity.is_some() || child.status == Shell::Queued;
    if !live && !newer_run {
        return;
    }
    agent.status = match (activity, &child.status) {
        (Some(Activity::Preparing | Activity::Starting), _)
        | (None, Shell::Preparing | Shell::Starting | Shell::Queued) => Status::Pending,
        (Some(Activity::Running), _) | (None, Shell::Running) => Status::Running,
        (Some(Activity::Waiting), _) | (None, Shell::Waiting) => Status::Waiting,
        (None, Shell::Idle) => Status::Idle,
        (None, Shell::Completed) => Status::Completed,
        (None, Shell::Interrupted | Shell::RolledBack) => Status::Interrupted,
        (None, Shell::Failed) => Status::Failed,
        (None, Shell::Cancelled) => Status::Cancelled,
    };
    let times = if live {
        (child.activity_run_started_at.clone().flatten(), None)
    } else {
        (
            child.latest_run_started_at.clone().flatten(),
            child.latest_run_completed_at.clone().flatten(),
        )
    };
    agent.started_at = times.0;
    agent.completed_at = times.1;
    agent.progress = None;
    agent.result = None;
    agent.error = None;
}

fn lineage_stop(
    parent: &ThreadId,
    child: &ThreadId,
    shell: &OrchestrationV2ShellSnapshot,
    agent: &OrchestrationV2Subagent,
    runtime: &RuntimeSubagent,
) -> Option<LineageStop> {
    let IdOrIndex::Id(id) = &agent.id else {
        return None;
    };
    if agent.thread_id != IdOrIndex::Id(parent.clone()) || !work_active(&runtime.status) {
        return None;
    }
    let restarted_app_agent =
        agent.origin == SubagentOrigin::AppOwned && !work_active(&agent.status);
    let run = match (&agent.run_id, restarted_app_agent) {
        (Some(IdOrIndex::Id(run)), false) => Some(run.clone()),
        _ => None,
    };
    let workflow = agent.workflow.as_ref().is_some_and(Option::is_some);
    let child_run = if workflow {
        if agent.status != OrchestrationV2TurnItemStatus::Running
            || agent.origin != SubagentOrigin::ProviderNative
            || agent.driver.0 != "claudeAgent"
        {
            return None;
        }
        None
    } else {
        runtime.started_at.as_ref()?;
        match agent.origin {
            SubagentOrigin::AppOwned => child_active_run(shell, child).cloned(),
            SubagentOrigin::ProviderNative => {
                if agent.driver.0 != "claudeAgent"
                    || run.is_none()
                    || !work_active(&agent.status)
                    || !agent.native_task_ref.as_ref().is_some_and(|task| {
                        task.strength == OrchestrationV2NativeRefStrength::Strong
                            && task.native_id.is_some()
                    })
                {
                    return None;
                }
                None
            }
        }
    };
    Some(LineageStop {
        agent: id.clone(),
        child: child.clone(),
        run,
        child_run,
        child_latest_run: if agent.origin == SubagentOrigin::AppOwned {
            shell
                .threads
                .iter()
                .find(|row| &row.id == child)
                .and_then(|row| row.latest_run_id.clone())
        } else {
            None
        },
        app_owned: agent.origin == SubagentOrigin::AppOwned,
        workflow,
    })
}

fn lineage_filtered(
    key: &ThreadKey,
    shell: &OrchestrationV2ShellSnapshot,
    projection: Option<&OrchestrationV2ThreadProjection>,
    hidden: &BTreeSet<ThreadKey>,
    hiding: bool,
) -> Lineage {
    use graph::RelationshipKind as Kind;
    let Ok(graph) = graph::derive_graph(
        shell.threads.iter().chain(&shell.archived_threads),
        projection,
    ) else {
        return Lineage::default();
    };
    let target = projection.and_then(graph::merge_back_target);
    let mut agents =
        projected_subagents_to_runtime(projection.map_or(&[], |p| p.subagents.as_slice()), |ms| {
            t3_contracts::wire::WireDateTime(crate::time::iso_from_epoch_ms(ms))
        });
    let mut rows = graph::immediate(&graph, &key.thread);
    graph::order_web_rows(&graph, &mut rows, &key.thread, target, |date| {
        crate::time::epoch_ms(&date.0)
    });
    let mut related = Vec::new();
    let current = graph.nodes.get(&key.thread).copied().flatten();
    let delegated = projection
        .and_then(|p| p.thread.delegated_from.as_ref().and_then(Option::as_ref))
        .or_else(|| current.and_then(|t| t.delegated_from.as_ref().and_then(Option::as_ref)));
    if let Some(parent) = delegated {
        related.push(RelatedThread {
            target: ThreadKey {
                environment: parent.environment_id.clone(),
                thread: parent.thread_id.clone(),
            },
            title: parent.title.clone(),
            kind: Relation::DelegatedFrom,
            status: None,
            previous: false,
            machine: None,
            lookup: false,
            driver: None,
            agent: None,
            stop: None,
        });
    }
    for row in rows {
        let thread = graph.nodes.get(&row.thread).copied().flatten();
        let parent = graph::is_parent(&row.edge, &key.thread);
        let target = ThreadKey {
            environment: key.environment.clone(),
            thread: row.thread.clone(),
        };
        if hidden.contains(&target)
            || (hiding && thread.is_none() && (row.edge.kind != Kind::Subagent || parent))
        {
            continue;
        }
        let kind = match (row.edge.kind, parent) {
            (_, false)
                if thread.is_some_and(|t| {
                    t.lineage.side_chat == Some(Some(true))
                        && t.lineage.parent_thread_id.as_ref() == Some(&key.thread)
                }) =>
            {
                Relation::SideChat
            }
            (Kind::Subagent, true) => Relation::ParentAgent,
            (Kind::Subagent, false) => Relation::Agent,
            (Kind::Transfer, _) => Relation::Transfer,
            (_, true) => Relation::Parent,
            _ => Relation::Fork,
        };
        let mut status = graph::row_status(&graph, &row);
        let agent = projection
            .filter(|_| kind == Relation::Agent)
            .and_then(|p| {
                p.subagents.iter().rfind(|a| {
                    a.child_thread_id.as_ref() == Some(&IdOrIndex::Id(row.thread.clone()))
                })
            });
        let runtime = agent.and_then(|agent| {
            let id = crate::thread_views::threads::execution::id_text(&agent.id);
            agents.iter_mut().find(|runtime| runtime.id == id)
        });
        let runtime = runtime.map(|runtime| {
            if let Some(thread) = thread {
                refresh_child_agent(runtime, thread);
            }
            &*runtime
        });
        let workflow_title = runtime.and_then(|a| a.workflow_name.as_deref());
        if agent.is_some_and(|agent| agent.workflow.as_ref().is_some_and(Option::is_some)) {
            status = agent.map(|agent| graph::item_status(&agent.status));
        }
        let agent_title = runtime
            .map(|a| a.title.as_str())
            .filter(|title| !title.is_empty());
        let agent_id = agent.and_then(|a| match &a.id {
            IdOrIndex::Id(id) => Some(id.clone()),
            IdOrIndex::Index(_) => None,
        });
        let stop = agent.zip(runtime).and_then(|(agent, runtime)| {
            lineage_stop(&key.thread, &row.thread, shell, agent, runtime)
        });
        related.push(RelatedThread {
            kind,
            status,
            previous: kind == Relation::Agent
                && matches!(
                    status,
                    Some("completed" | "failed" | "cancelled" | "interrupted" | "idle")
                ),
            lookup: !shell.threads.iter().any(|t| t.id == row.thread)
                && agent_title.is_none()
                && workflow_title.is_none(),
            title: workflow_title
                .or_else(|| thread.map(|t| t.title.as_str()))
                .or(agent_title)
                .unwrap_or(&row.thread.0)
                .to_owned(),
            target,
            machine: None,
            driver: agent.map(|a| a.driver.0.clone()),
            agent: agent_id,
            stop,
        });
    }
    if let Some(p) = projection {
        for agent in &p.subagents {
            if let Some(Some(child)) = &agent.remote_child {
                let status = graph::item_status(&agent.status);
                related.push(RelatedThread {
                    target: ThreadKey {
                        environment: child.environment_id.clone(),
                        thread: child.thread_id.clone(),
                    },
                    kind: Relation::RemoteAgent,
                    title: agent.title.clone().unwrap_or_else(|| "Subagent".into()),
                    machine: Some(child.label.clone()),
                    status: Some(status),
                    previous: matches!(
                        status,
                        "completed" | "failed" | "cancelled" | "interrupted" | "idle"
                    ),
                    lookup: false,
                    driver: None,
                    agent: None,
                    stop: None,
                });
            }
        }
    }
    let merge = target
        .zip(projection.and_then(workflows::resolve_latest_merge_back_run))
        .and_then(|(target, run)| match &run.id {
            IdOrIndex::Id(id) => Some((target.clone(), id.clone())),
            _ => None,
        });
    Lineage {
        rows: related,
        agents,
        merge_target: target.cloned(),
        merge,
        can_detach: projection.is_some_and(workflows::can_detach_thread_provider_session),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unsent_and_uncertain_commands_have_distinct_outcomes() {
        assert!(matches!(
            delivery(RpcCallError::NotSent(ClientError::Disconnected)),
            ClientError::SessionChanged
        ));
        for error in [
            RpcCallError::Unknown,
            RpcCallError::Interrupted,
            RpcCallError::Defect,
            RpcCallError::InvalidResponse,
            RpcCallError::Overflow,
        ] {
            assert!(matches!(delivery(error), ClientError::DeliveryUnknown));
        }
        assert!(matches!(
            delivery(RpcCallError::Rejected(vec![])),
            ClientError::Rejected { .. }
        ));
    }
}

#[cfg(test)]
#[path = "lineage_tests.rs"]
mod bound_actions;
