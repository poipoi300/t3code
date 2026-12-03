use super::{
    AppDownload, AppFailure, AppOperation, GuestGeneration,
    downloads::{DownloadBytes, check_download_count, download_bytes, download_prompt},
};
use crate::{
    ClientError,
    composition::ClientRuntime,
    platform::Platform,
    rpc::{RpcEndpoint, SessionEndpoint},
    services::sessions::SessionBoundAction,
    types::ThreadKey,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use t3_contracts::{
    auth::AuthEnvironmentScope::{self, OrchestrationOperate, OrchestrationRead},
    base_schemas::{TrimmedNonEmptyString, TurnItemId},
    mcp_apps::{
        McpAppCallToolInput, McpAppCallToolResult, McpAppReadResourceInput,
        McpAppReadResourceResult, McpAppToolInfo, McpAppToolInfoInput,
        McpAppUpdateModelContextInput,
    },
    orchestration_v2::{OrchestrationV2GetTurnItemInput, OrchestrationV2TurnItem},
    rpc::{
        WsMcpAppsCallToolRpc, WsMcpAppsReadResourceRpc, WsMcpAppsToolInfoRpc,
        WsMcpAppsUpdateModelContextRpc, WsOrchestrationV2GetTurnItemRpc,
    },
};

/// The row, not the guest message, supplies the environment, source item and conversation.
#[derive(Clone)]
pub struct McpAppRequests<P: Platform + Clone + 'static> {
    runtime: ClientRuntime<P>,
    source: ThreadKey,
    conversation: ThreadKey,
    item: TurnItemId,
    generation: GuestGeneration,
}

impl<P: Platform + Clone + 'static> McpAppRequests<P> {
    pub fn new(
        runtime: ClientRuntime<P>,
        source: ThreadKey,
        conversation: ThreadKey,
        item: TurnItemId,
        generation: GuestGeneration,
    ) -> Result<Self, ClientError> {
        if source.environment != conversation.environment {
            return Err(ClientError::EnvironmentMismatch);
        }
        Ok(Self {
            runtime,
            source,
            conversation,
            item,
            generation,
        })
    }

    pub async fn tool_call(
        &self,
        revision: String,
    ) -> Result<Option<(Value, Option<McpAppCallToolResult>)>, AppFailure> {
        let endpoint = self.endpoint()?;
        let result = self
            .rpc::<WsOrchestrationV2GetTurnItemRpc>(
                &endpoint,
                OrchestrationRead,
                OrchestrationV2GetTurnItemInput {
                    thread_id: self.source.thread.clone(),
                    item_id: self.item.clone(),
                    revision: Some(Some(revision)),
                },
            )
            .await?;
        let Some(OrchestrationV2TurnItem::DynamicTool(item)) = result.item else {
            return Ok(None);
        };
        let result = item
            .output
            .flatten()
            .and_then(|output| serde_json::from_value(output.get("result")?.clone()).ok());
        Ok(Some((item.input, result)))
    }

    pub async fn tool_info(&self, name: String) -> Result<McpAppToolInfo, AppFailure> {
        let endpoint = self.endpoint()?;
        self.info(&endpoint, TrimmedNonEmptyString(name)).await
    }

    pub async fn read_resource(&self, uri: String) -> Result<McpAppReadResourceResult, AppFailure> {
        let endpoint = self.endpoint()?;
        self.rpc::<WsMcpAppsReadResourceRpc>(
            &endpoint,
            OrchestrationRead,
            McpAppReadResourceInput {
                thread_id: self.source.thread.clone(),
                item_id: self.item.clone(),
                uri: TrimmedNonEmptyString(uri),
            },
        )
        .await
    }

    /// TS `downloadFile`'s question: `Save {names} from {server}?`. A file linked to a resource is
    /// read on the session the reader answered on, so a reply after a reconnect or another
    /// selection refuses instead of reading on a session the reader never saw.
    pub async fn approve_download<F: std::future::Future<Output = bool>>(
        &self,
        files: &[AppDownload],
        server: &str,
        confirm: impl FnOnce(String) -> F,
    ) -> Result<(), AppFailure> {
        self.live()?;
        check_download_count(files)?;
        // TS saves an embedded file without the server; only a linked one is read on a session.
        let linked = files
            .iter()
            .any(|file| matches!(file, AppDownload::Link { .. }));
        let binding = if linked {
            Some(self.action_session()?.0)
        } else {
            None
        };
        let prompt = download_prompt(files, server);
        match binding {
            Some(binding) => self.approve(&binding, confirm(prompt)).await,
            None if confirm(prompt).await => self.live(),
            None => Err(refused("Declined by the user.")),
        }
    }

    /// One file's bytes: an embedded file's own, or the first content of its linked resource.
    pub async fn download_bytes(&self, file: &AppDownload) -> Result<DownloadBytes, AppFailure> {
        self.live()?;
        let content = match file {
            AppDownload::Link { uri, .. } => self
                .read_resource(uri.clone())
                .await?
                .contents
                .into_iter()
                .next(),
            AppDownload::Embedded { .. } => None,
        };
        download_bytes(file, content.as_ref())
    }

    pub async fn run<F: std::future::Future<Output = bool>>(
        &self,
        operation: AppOperation,
        server: &str,
        confirm: impl FnOnce(String) -> F,
    ) -> Result<Value, AppFailure> {
        self.live()?;
        let server = one_line(server);
        let server = server.as_str();
        match operation {
            AppOperation::CallTool { name, arguments } => {
                let (binding, endpoint) = self.action_session()?;
                let name = TrimmedNonEmptyString(name);
                let tool = self.info(&endpoint, name.clone()).await?;
                if !tool.callable {
                    return Err(refused("This app cannot call that tool."));
                }
                self.check(&endpoint, OrchestrationOperate, "mcpApps.callTool")?;
                if !tool.read_only {
                    let title = Some(one_line(&tool.title.flatten().unwrap_or_default()))
                        .filter(|title| !title.is_empty())
                        .unwrap_or_else(|| one_line(&name.0));
                    let args = serde_json::to_string_pretty(&arguments).map_err(failed)?;
                    self.approve(
                        &binding,
                        confirm(format!("Allow {server} to run {title}?\n{args}")),
                    )
                    .await?;
                }
                let arguments = serde_json::from_value(arguments).map_err(failed)?;
                let result = self
                    .rpc::<WsMcpAppsCallToolRpc>(
                        &endpoint,
                        OrchestrationOperate,
                        McpAppCallToolInput {
                            thread_id: self.source.thread.clone(),
                            item_id: self.item.clone(),
                            name,
                            arguments,
                        },
                    )
                    .await?;
                serde_json::to_value(result).map_err(failed)
            }
            AppOperation::ReadResource(uri) => {
                serde_json::to_value(self.read_resource(uri).await?).map_err(failed)
            }
            AppOperation::UpdateModelContext(context) => {
                let (binding, endpoint) = self.action_session()?;
                self.check(
                    &endpoint,
                    OrchestrationOperate,
                    "mcpApps.updateModelContext",
                )?;
                let payload = serde_json::to_string_pretty(&context).map_err(failed)?;
                self.approve(
                    &binding,
                    confirm(format!(
                        "Allow {server} to update this conversation's model context?\n{payload}"
                    )),
                )
                .await?;
                let content = context.get("content").and_then(Value::as_array).cloned();
                let structured_content = context
                    .get("structuredContent")
                    .cloned()
                    .map(serde_json::from_value::<BTreeMap<_, _>>)
                    .transpose()
                    .map_err(failed)?;
                self.rpc::<WsMcpAppsUpdateModelContextRpc>(
                    &endpoint,
                    OrchestrationOperate,
                    McpAppUpdateModelContextInput {
                        thread_id: self.source.thread.clone(),
                        item_id: self.item.clone(),
                        conversation_thread_id: self.conversation.thread.clone(),
                        content: content.map(Some),
                        structured_content: structured_content.map(Some),
                    },
                )
                .await?;
                Ok(json!({}))
            }
            AppOperation::Message(text) => {
                let (binding, endpoint) = self.action_session()?;
                self.check(
                    &endpoint,
                    OrchestrationOperate,
                    "orchestration.dispatchCommand",
                )?;
                self.approve(
                    &binding,
                    confirm(format!("Send this message from {server}?\n{text}")),
                )
                .await?;
                self.check(
                    &endpoint,
                    OrchestrationOperate,
                    "orchestration.dispatchCommand",
                )?;
                let messages = self
                    .runtime
                    .messages(&self.conversation.environment)
                    .ok_or_else(|| failed(ClientError::Disconnected))?;
                messages
                    .submit_app_message(&self.conversation, text)
                    .await
                    .map_err(failed)?;
                self.live()?;
                Ok(json!({}))
            }
            _ => Err(refused("This operation needs a document surface.")),
        }
    }

    async fn info(
        &self,
        endpoint: &SessionEndpoint,
        name: TrimmedNonEmptyString,
    ) -> Result<McpAppToolInfo, AppFailure> {
        self.rpc::<WsMcpAppsToolInfoRpc>(
            endpoint,
            OrchestrationRead,
            McpAppToolInfoInput {
                thread_id: self.source.thread.clone(),
                item_id: self.item.clone(),
                name,
            },
        )
        .await
    }

    async fn rpc<M: t3_contracts::rpc::RpcMethod>(
        &self,
        endpoint: &SessionEndpoint,
        scope: AuthEnvironmentScope,
        input: M::Payload,
    ) -> Result<M::Success, AppFailure> {
        self.check(endpoint, scope, M::TAG)?;
        let result = endpoint.call::<M>(input).await.map_err(failed)?;
        self.live()?;
        Ok(result)
    }

    fn endpoint(&self) -> Result<SessionEndpoint, AppFailure> {
        self.live()?;
        self.runtime
            .client(&self.source.environment)
            .and_then(|client| client.session())
            .ok_or_else(|| failed(ClientError::Disconnected))
    }

    fn check(
        &self,
        endpoint: &SessionEndpoint,
        scope: AuthEnvironmentScope,
        method: &str,
    ) -> Result<(), AppFailure> {
        self.live()?;
        if endpoint.environment() != self.source.environment {
            return Err(failed(ClientError::EnvironmentMismatch));
        }
        if endpoint.grants_scope(scope) != Some(true) {
            return Err(failed(ClientError::PermissionDenied {
                method: method.into(),
            }));
        }
        Ok(())
    }

    fn action_session(
        &self,
    ) -> Result<(SessionBoundAction<ThreadKey>, SessionEndpoint), AppFailure> {
        let binding = self
            .runtime
            .bind_action(&self.source.environment, self.source.clone())
            .map_err(failed)?;
        let endpoint = binding
            .endpoint(&self.runtime, Some(&self.source))
            .map_err(failed)?;
        Ok((binding, endpoint))
    }

    async fn approve(
        &self,
        binding: &SessionBoundAction<ThreadKey>,
        answer: impl std::future::Future<Output = bool>,
    ) -> Result<(), AppFailure> {
        if !answer.await {
            return Err(refused("Declined by the user."));
        }
        self.live()?;
        binding
            .check(&self.runtime, Some(&self.source))
            .map_err(|error| AppFailure::Refused(error.to_string()))
    }

    fn live(&self) -> Result<(), AppFailure> {
        if self.generation.is_live() {
            Ok(())
        } else {
            Err(refused("The app document is closed."))
        }
    }
}

/// Server-chosen names go into a confirmation prompt whose dialog title is the first line ending in
/// `?`. Line breaks and other control characters would let a name write that line, so each run of
/// them becomes one space.
pub(super) fn one_line(text: &str) -> String {
    text.split(|c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_owned()
}

fn refused(message: &str) -> AppFailure {
    AppFailure::Refused(message.into())
}

fn failed(error: impl std::fmt::Display) -> AppFailure {
    AppFailure::Failed(error.to_string())
}
