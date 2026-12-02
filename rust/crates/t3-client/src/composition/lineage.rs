//! Thread Details actions use the session that supplied the row, including the destination
//! session for a delegated parent. A side-chat message makes one delivery attempt.
use super::ClientRuntime;
use crate::{
    ClientError,
    operations::{allocate_command_id, derive_thread_title_seed},
    platform::Platform,
    rpc::{RpcCallError, RpcEndpoint, SessionEndpoint},
    services::sessions::SessionBoundAction,
    thread_views::{relationships as graph, threads::workflows},
    types::{Generation, SyncStatus, ThreadId, ThreadKey},
};
use futures::{
    FutureExt, StreamExt,
    future::{Either, select},
};
use serde_json::{Value, json};
use std::rc::Rc;
use t3_contracts::{
    base_schemas::RunId,
    orchestration_v2::*,
    orchestration_v2_id_table::IdOrIndex,
    rpc::{WsOrchestrationV2DispatchCommandRpc, WsOrchestrationV2GetThreadTitlesRpc},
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
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Lineage {
    pub rows: Vec<RelatedThread>,
    pub merge_target: Option<ThreadId>,
    pub merge: Option<(ThreadId, RunId)>,
    pub can_detach: bool,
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
        lineage(&self.key, &shell, projection.as_deref())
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
        let message = allocate_command_id(&client.inner.platform, None)?;
        let send = json!({
            "type": "message.dispatch",
            "threadId": child,
            "messageId": message,
            "text": text,
            "createdBy": "user",
            "creationSource": client.creation_source(),
            "attachments": [],
            "modelSelection": model,
            "titleSeed": derive_thread_title_seed(text, &[], &[]),
            "deliveryIntent": "auto",
            "dispatchMode": {"type": "start_immediately"},
        });
        self.dispatch(client, selected, send).await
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
            json!({"type":"run.interrupt","threadId":child,"runId":run}),
        )
        .await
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

fn delivery(error: RpcCallError) -> ClientError {
    match error {
        RpcCallError::NotSent(_) => ClientError::SessionChanged,
        RpcCallError::Rejected(_) => error.into_client_error(),
        _ => ClientError::DeliveryUnknown,
    }
}

fn lineage(
    key: &ThreadKey,
    shell: &OrchestrationV2ShellSnapshot,
    projection: Option<&OrchestrationV2ThreadProjection>,
) -> Lineage {
    use graph::RelationshipKind as Kind;
    let Ok(graph) = graph::derive_graph(
        shell.threads.iter().chain(&shell.archived_threads),
        projection,
    ) else {
        return Lineage::default();
    };
    let target = projection.and_then(graph::merge_back_target);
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
        });
    }
    for row in rows {
        let thread = graph.nodes.get(&row.thread).copied().flatten();
        let parent = graph::is_parent(&row.edge, &key.thread);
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
        let status = graph::row_status(&graph, &row);
        let agent = projection.and_then(|p| {
            p.subagents
                .iter()
                .find(|a| a.child_thread_id.as_ref() == Some(&IdOrIndex::Id(row.thread.clone())))
        });
        let agent_title = agent.and_then(|a| a.title.as_deref());
        related.push(RelatedThread {
            kind,
            status,
            previous: kind == Relation::Agent
                && matches!(
                    status,
                    Some("completed" | "failed" | "cancelled" | "interrupted" | "idle")
                ),
            lookup: !shell.threads.iter().any(|t| t.id == row.thread) && agent_title.is_none(),
            title: thread
                .map(|t| t.title.as_str())
                .or(agent_title)
                .unwrap_or(&row.thread.0)
                .to_owned(),
            target: ThreadKey {
                environment: key.environment.clone(),
                thread: row.thread,
            },
            machine: None,
            driver: agent.map(|a| a.driver.0.clone()),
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
