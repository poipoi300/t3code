//! Machine notices from useSystemComposerBanners and ComposerFeedback; delivery failures stay
//! in the timeline.
mod feedback;
pub(crate) use feedback::FeedbackStore;
pub use feedback::{FeedbackSend, feedback_uploading, send_codex_feedback};

use super::{send::Changes, target::ComposerTarget};
use crate::{
    ClientError,
    composition::{ClientRuntime, usage::ResetCreditTarget},
    connection::{PresentationPhase, present_connection_state},
    platform::Platform,
    rpc::RpcEndpoint,
    services::{
        sessions::SessionBoundAction,
        usage::limits::{ResetCreditChoice, reset_credit_choices},
    },
    store::Scope,
    thread_views::threads::execution::{
        derive_latest_thread_run, derive_thread_structure_runtime, limit_recovery_owns_snooze,
    },
};
use futures::{FutureExt, StreamExt, future::LocalBoxFuture, stream::LocalBoxStream};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};
use t3_contracts::{
    auth::AuthEnvironmentScope,
    base_schemas::RunId,
    orchestration_v2::{
        AppThreadSettledOverride, CommandThreadMetadataUpdate, OrchestrationV2Command,
        OrchestrationV2LimitRecovery, OrchestrationV2LimitRecoveryUpdate,
        OrchestrationV2ProviderFailureClass, OrchestrationV2RunStatus, RuntimeRequestStatus,
    },
    orchestration_v2_id_table::IdOrIndex,
    provider_usage_limits::{
        ProviderConsumeResetCreditInput, ProviderConsumeResetCreditResult,
        ProviderInstanceConsumeResetCreditInput, UsageLimitSourceConsumeResetCreditInput,
    },
    rpc::WsOrchestrationV2DispatchCommandRpc,
    wire::WireDateTime,
};

pub const CHATGPT_USAGE_LIMIT_CODE: &str = "chatgpt_usage_limit";
pub const CHATGPT_WORKSPACE_USAGE_LIMIT_CODE: &str = "chatgpt_workspace_usage_limit";

#[derive(Clone, Debug, PartialEq)]
pub struct UsageLimitRecoveryState {
    pub environment_id: crate::types::EnvironmentId,
    pub run_id: RunId,
    pub error_code: Option<String>,
    pub reset_at: Option<String>,
    pub stopped_at: String,
    pub settled: bool,
    pub request_pending: bool,
    pub snoozed_until: Option<String>,
    pub recovery: Option<OrchestrationV2LimitRecovery>,
    pub can_schedule: bool,
    pub resumes: bool,
    pub snoozed: bool,
    pub reset_passed: bool,
    pub display_at: Option<String>,
    pub is_workspace_limit: bool,
    pub is_chatgpt: bool,
    pub reset_credits: Vec<ResetCreditChoice>,
    pub can_redeem_credit: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BannerVariant {
    Default,
    Info,
    Success,
    Warning,
    Error,
}
/// ComposerBannerStack.tsx `group`: machine problems first, then what needs attention.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BannerGroup {
    Environment,
    Attention,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BannerAction {
    pub id: String,
    pub label: String,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BannerIcon {
    Disconnected,
    UpdateRunning,
    UpdateFailed,
    Feedback,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposerNotice {
    pub id: String,
    pub variant: BannerVariant,
    pub group: BannerGroup,
    pub title: String,
    pub title_template: &'static str,
    pub title_arguments: BTreeMap<String, String>,
    pub icon: BannerIcon,
    pub description: Option<String>,
    pub description_is_key: bool,
    pub actions: Vec<BannerAction>,
    pub dismiss_label: Option<String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BannerOutcome {
    Unchanged,
    NavigateHome,
}
pub(crate) type UpdateDismissals = Rc<
    RefCell<
        crate::view_logic::session::version::UpdateFailureDismissals<
            crate::services::updates::ServerUpdateState,
        >,
    >,
>;
#[derive(Default)]
struct State {
    reconnect_since: Option<u64>,
    unavailable_since: Option<u64>,
    notices: Vec<Rc<ComposerNotice>>,
    changes: Changes,
    client_version: Option<String>,
}
#[derive(Clone)]
pub struct ComposerBannersSession<P: Platform + Clone + 'static> {
    runtime: ClientRuntime<P>,
    platform: P,
    target: ComposerTarget,
    state: Rc<RefCell<State>>,
    dismissals: UpdateDismissals,
}
impl<P: Platform + Clone + 'static> ComposerBannersSession<P> {
    pub fn new(runtime: ClientRuntime<P>, platform: P, target: ComposerTarget) -> Self {
        let dismissals = runtime.composer_update_dismissals();
        Self {
            runtime,
            platform,
            target,
            state: Rc::default(),
            dismissals,
        }
    }
    pub async fn load_client_version(&self) {
        if let Ok(presentation) = self.platform.client_presentation().await {
            let mut state = self.state.borrow_mut();
            state.client_version = presentation.app_version.map(|version| version.0);
            state.changes.notify();
        }
    }
    pub fn snapshot(&self) -> Vec<Rc<ComposerNotice>> {
        let Some(id) = self.target.environment() else {
            return vec![];
        };
        let Some(entry) = self
            .runtime
            .environments()
            .into_iter()
            .find(|entry| &entry.id == id)
        else {
            return vec![];
        };
        let presentation = present_connection_state(&entry.state);
        let reconnecting = matches!(
            presentation.phase,
            PresentationPhase::Connecting | PresentationPhase::Reconnecting
        );
        let unavailable = presentation.phase != PresentationPhase::Connected;
        let update_resource = self.runtime.composer_server_updates().state(id.clone());
        let snapshot = self.runtime.store().snapshot();
        let config = snapshot
            .environments
            .get(id)
            .and_then(|environment| environment.config.as_deref());
        let current_update = update_resource.snapshot().value;
        let update = crate::services::updates::update_state_for_server_version(
            current_update.as_deref().cloned().unwrap_or_default(),
            config.map(|config| config.environment.server_version.0.as_str()),
        );
        let updating = matches!(
            update,
            crate::services::updates::ServerUpdateState::Running { .. }
        );
        let now = self.platform.monotonic_ms();
        let mut state = self.state.borrow_mut();
        if reconnecting {
            state.reconnect_since.get_or_insert(now);
        } else {
            state.reconnect_since = None;
        }
        if unavailable {
            state.unavailable_since.get_or_insert(now);
        } else {
            state.unavailable_since = None;
        }
        let mut next = match &self.target {
            ComposerTarget::Thread(key) => {
                feedback::notices(&self.runtime.composer_feedback(), key)
            }
            _ => vec![],
        };
        let can_disconnect = unavailable
            && state
                .unavailable_since
                .is_some_and(|start| now.saturating_sub(start) >= 20_000)
            && !entry
                .routes
                .iter()
                .any(|route| route.mode == crate::connection::ConnectionMode::Local);
        if unavailable
            && (presentation.awaiting_approval
                || !reconnecting
                || !updating
                    && state.reconnect_since.is_some_and(|start| {
                        now.saturating_sub(start)
                            >= crate::view_logic::chat_view::ENVIRONMENT_RECONNECT_WARNING_GRACE_MS
                    }))
        {
            let mut actions = vec![];
            if presentation.phase != PresentationPhase::Connecting {
                actions.push(BannerAction {
                    id: "reconnect".into(),
                    label: if reconnecting {
                        "Retry now"
                    } else {
                        "Reconnect"
                    }
                    .into(),
                });
            }
            if can_disconnect {
                actions.push(BannerAction {
                    id: "disconnect".into(),
                    label: "Disconnect server".into(),
                });
            }
            next.push(ComposerNotice {
                id: format!("environment-unavailable:{}", id.0),
                group: BannerGroup::Environment,
                variant: if presentation.phase == PresentationPhase::Error {
                    BannerVariant::Error
                } else {
                    BannerVariant::Warning
                },
                icon: BannerIcon::Disconnected,
                title_template: if presentation.awaiting_approval {
                    "{environment} is waiting to approve this device"
                } else if reconnecting {
                    "{environment} is reconnecting"
                } else {
                    "{environment} is offline"
                },
                title_arguments: BTreeMap::from([("environment".into(), entry.label.clone())]),
                title: if presentation.awaiting_approval {
                    format!("{} is waiting to approve this device", entry.label)
                } else {
                    format!(
                        "{} is {}",
                        entry.label,
                        if reconnecting {
                            "reconnecting"
                        } else {
                            "offline"
                        }
                    )
                },
                description: if presentation.awaiting_approval {
                    presentation.error
                } else {
                    self.runtime
                        .diagnosis(id, None)
                        .map(|diagnosis| diagnosis.headline)
                },
                description_is_key: false,
                actions,
                dismiss_label: None,
            });
        }
        use crate::services::updates::{ServerUpdateStage, ServerUpdateState};
        let dismissed = current_update.as_ref().is_some_and(|current| {
            self.dismissals
                .borrow()
                .contains(current, matches!(update, ServerUpdateState::Failed { .. }))
        });
        if !dismissed
            && let ServerUpdateState::Running { stage, .. }
            | ServerUpdateState::Failed { stage, .. } = &update
        {
            let failed = matches!(update, ServerUpdateState::Failed { .. });
            let label = if self.runtime.environments().len() > 1 {
                format!("{} server", entry.label)
            } else {
                "server".into()
            };
            let description = match &update {
                ServerUpdateState::Failed { message, .. } => message.clone(),
                _ => match stage {
                    ServerUpdateStage::Downloading | ServerUpdateStage::Installing => {
                        "Downloading…"
                    }
                    ServerUpdateStage::Resuming => "Restarting…",
                }
                .into(),
            };
            let can_retry = failed
                && state.client_version.as_ref().is_some_and(|version| {
                    config.is_some_and(|config| {
                        crate::view_logic::session::version::resolve_server_config_version_mismatch(Some(config),version).is_some()
                            && config.environment.capabilities.server_self_update.as_ref().is_some_and(|capability|*capability!=t3_contracts::environment::ServerSelfUpdateCapability::DesktopManaged||crate::view_logic::session::version::supports_desktop_app_update(Some(config)))
                            && self.runtime.client(id).and_then(|client|client.session()).is_some_and(|endpoint|endpoint.available::<t3_contracts::rpc::WsServerUpdateServerRpc>(&t3_contracts::server::ServerSelfUpdateInput{target_version:t3_contracts::base_schemas::TrimmedNonEmptyString(version.clone()),channel:None,target_database_migration:None}))
                    })
                });
            next.push(ComposerNotice {
                id: format!("server-version:{}", id.0),
                group: BannerGroup::Environment,
                variant: if failed {
                    BannerVariant::Error
                } else {
                    BannerVariant::Default
                },
                icon: if failed {
                    BannerIcon::UpdateFailed
                } else {
                    BannerIcon::UpdateRunning
                },
                title_template: if failed {
                    "Could not update {server}"
                } else {
                    "Updating {server}"
                },
                title_arguments: BTreeMap::from([("server".into(), label.clone())]),
                title: format!(
                    "{} {}",
                    if failed {
                        "Could not update"
                    } else {
                        "Updating"
                    },
                    label
                ),
                description: Some(description),
                description_is_key: !failed,
                actions: if can_retry {
                    vec![BannerAction {
                        id: "update".into(),
                        label: "Retry".into(),
                    }]
                } else if !failed && can_disconnect {
                    vec![BannerAction {
                        id: "disconnect".into(),
                        label: "Disconnect server".into(),
                    }]
                } else {
                    vec![]
                },
                dismiss_label: failed.then(|| "Dismiss update notice".into()),
            });
        }
        let prior = std::mem::take(&mut state.notices);
        state.notices = next
            .into_iter()
            .map(|notice| {
                prior
                    .iter()
                    .find(|p| ***p == notice)
                    .cloned()
                    .unwrap_or_else(|| Rc::new(notice))
            })
            .collect();
        state.notices.clone()
    }
    pub fn changes(&self) -> LocalBoxStream<'static, ()> {
        let mut sources = vec![
            self.runtime.changes(),
            self.state.borrow().changes.subscribe(),
            self.runtime.composer_feedback().changes(),
        ];
        if let Some(environment) = self.target.environment() {
            sources.push(
                self.runtime
                    .composer_server_updates()
                    .state(environment.clone())
                    .observe(self.platform.monotonic_ms())
                    .map(|_| ())
                    .boxed_local(),
            );
        }
        if let ComposerTarget::Thread(key) = &self.target {
            let thread_key = key.clone();
            sources.push(
                self.runtime
                    .store()
                    .subscribe_environment(&key.environment)
                    .filter_map(move |change| {
                        let matched = change.scopes.iter().any(
                            |scope| matches!(scope, Scope::Thread(thread) if thread == &thread_key),
                        );
                        async move { matched.then_some(()) }
                    })
                    .boxed_local(),
            );
        }
        let changes = futures::stream::select_all(sources).boxed_local();
        futures::stream::unfold((self.clone(),changes,true),|(this,mut changes,first)|async move {
            this.snapshot();
            if first { return Some(((),(this,changes,false))); }
            let deadline = {
                let state=this.state.borrow();let now=this.platform.monotonic_ms();
                let mut soonest = [state.reconnect_since.map(|start|start.saturating_add(crate::view_logic::chat_view::ENVIRONMENT_RECONNECT_WARNING_GRACE_MS)),state.unavailable_since.map(|start|start.saturating_add(20_000))].into_iter().flatten().filter(|deadline|*deadline>now).min();
                if let Some(recovery) = this.usage_limit_recovery()
                    && let Some(reset_at) = recovery.reset_at.as_deref().and_then(crate::time::epoch_ms)
                {
                    let epoch_now = i64::try_from(this.platform.now_epoch_ms()).unwrap_or(i64::MAX);
                    if reset_at > epoch_now {
                        let delta = u64::try_from(reset_at - epoch_now).unwrap_or(u64::MAX);
                        let target = now.saturating_add(delta);
                        soonest = Some(soonest.map_or(target, |current| current.min(target)));
                    }
                }
                soonest
            };
            if let Some(deadline)=deadline {
                let timer=this.platform.sleep(deadline.saturating_sub(this.platform.monotonic_ms()));
                if let futures::future::Either::Left((None,_))=futures::future::select(changes.next(),timer).await {return None;}
            } else {changes.next().await?;}
            Some(((),(this,changes,false)))
        }).boxed_local()
    }
    pub fn usage_limit_recovery(&self) -> Option<UsageLimitRecoveryState> {
        let ComposerTarget::Thread(key) = &self.target else {
            return None;
        };
        let snapshot = self.runtime.store().snapshot();
        let env = snapshot.environments.get(&key.environment)?;
        let projection = env.threads.get(&key.thread)?.projection.as_deref()?;
        let millis = |value: &WireDateTime| crate::time::epoch_ms(&value.0).unwrap_or(0);
        let runtime = derive_thread_structure_runtime(projection, &millis)?;
        if runtime.status != Some(OrchestrationV2RunStatus::Failed)
            || runtime.last_error_class != Some(OrchestrationV2ProviderFailureClass::UsageLimit)
        {
            return None;
        }
        let latest_run = derive_latest_thread_run(projection, &millis)?;
        let IdOrIndex::Id(run_id) = latest_run.run_id else {
            return None;
        };
        let reset_at = runtime.usage_limit_reset_at.clone();
        let stopped_at = latest_run
            .completed_at
            .as_ref()
            .unwrap_or(&projection.thread.updated_at)
            .0
            .clone();
        let settled = projection.thread.settled_override == Some(AppThreadSettledOverride::Settled);
        let request_pending = projection
            .runtime_requests
            .iter()
            .any(|request| request.status == RuntimeRequestStatus::Pending);
        let recovery = projection
            .thread
            .limit_recovery
            .as_ref()
            .and_then(Option::as_ref)
            .cloned();
        let snoozed_until = projection
            .thread
            .snoozed_until
            .as_ref()
            .and_then(Option::as_ref)
            .map(|value| value.0.clone());
        let reset_ms = reset_at.as_deref().and_then(crate::time::epoch_ms);
        let stopped_ms = crate::time::epoch_ms(&stopped_at);
        let can_schedule = !settled
            && !request_pending
            && reset_ms
                .zip(stopped_ms)
                .is_some_and(|(reset, stopped)| reset > stopped);
        let resumes = can_schedule
            && recovery.as_ref().is_some_and(|current| {
                current.run_id == run_id
                    && reset_at.as_deref() == Some(current.reset_at.0.as_str())
                    && current.auto_resume
            });
        let now_ms = i64::try_from(self.platform.now_epoch_ms()).unwrap_or(i64::MAX);
        let reset_passed = reset_ms.is_some_and(|reset| reset <= now_ms);
        let snoozed = limit_recovery_owns_snooze(
            Some(&IdOrIndex::Id(run_id.clone())),
            reset_at.as_deref(),
            recovery.as_ref(),
            snoozed_until.as_deref(),
            crate::time::epoch_ms,
        ) && !reset_passed;
        let display_at = if resumes
            && let (Some(reset), Some(snooze)) = (
                reset_ms,
                snoozed_until.as_deref().and_then(crate::time::epoch_ms),
            )
            && snooze > reset
        {
            snoozed_until.clone()
        } else {
            reset_at.clone()
        };
        let error_code = runtime.last_error_code.clone();
        let is_workspace_limit = error_code.as_deref() == Some(CHATGPT_WORKSPACE_USAGE_LIMIT_CODE);
        let is_chatgpt =
            is_workspace_limit || error_code.as_deref() == Some(CHATGPT_USAGE_LIMIT_CODE);
        let can_redeem_credit = self
            .runtime
            .client(&key.environment)
            .and_then(|client| client.session())
            .and_then(|session| session.grants_scope(AuthEnvironmentScope::ProvidersManage))
            == Some(true);
        let instance_id = match &projection.thread.provider_instance_id {
            IdOrIndex::Id(id) => id.clone(),
            IdOrIndex::Index(_) => projection.thread.model_selection.instance_id.clone(),
        };
        let reset_credits = env
            .config
            .as_deref()
            .map(|config| {
                thread_reset_credit_choices(config, &key.environment, &instance_id, now_ms)
            })
            .unwrap_or_default();
        Some(UsageLimitRecoveryState {
            environment_id: key.environment.clone(),
            run_id,
            error_code,
            reset_at,
            stopped_at,
            settled,
            request_pending,
            snoozed_until,
            recovery,
            can_schedule,
            resumes,
            snoozed,
            reset_passed,
            display_at,
            is_workspace_limit,
            is_chatgpt,
            reset_credits,
            can_redeem_credit,
        })
    }
    pub fn update_limit_recovery(
        &self,
        update: OrchestrationV2LimitRecoveryUpdate,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let ComposerTarget::Thread(key) = self.target.clone() else {
            return futures::future::ready(Err(ClientError::EnvironmentMismatch)).boxed_local();
        };
        let binding = self.runtime.bind_action(&key.environment, key.clone());
        let runtime = self.runtime.clone();
        let command_id = crate::operations::allocate_command_id(&self.platform, None);
        async move {
            let binding = binding?;
            let command_id = command_id?;
            let endpoint = binding.endpoint(&runtime, Some(&key))?;
            let command = OrchestrationV2Command::ThreadMetadataUpdate(Box::new(
                CommandThreadMetadataUpdate {
                    command_id,
                    thread_id: t3_contracts::base_schemas::ThreadId(key.thread.0.clone()),
                    title: None,
                    regenerate_title: None,
                    branch: None,
                    worktree_path: None,
                    expected_worktree_path: None,
                    expected_branch: None,
                    expected_empty: None,
                    limit_recovery: Some(Some(update)),
                    linked_pull_request: None,
                    continuation: None,
                },
            ));
            endpoint
                .command::<WsOrchestrationV2DispatchCommandRpc>(command)
                .await
                .map(|_| ())
                .map_err(|error| match error {
                    crate::rpc::RpcCallError::NotSent(_) => ClientError::SessionChanged,
                    crate::rpc::RpcCallError::Unknown => ClientError::DeliveryUnknown,
                    other => other.into_client_error(),
                })
        }
        .boxed_local()
    }
    pub fn bind_reset_credit(
        &self,
        input: ProviderConsumeResetCreditInput,
    ) -> Result<SessionBoundAction<ResetCreditTarget>, ClientError> {
        let ComposerTarget::Thread(key) = &self.target else {
            return Err(ClientError::EnvironmentMismatch);
        };
        self.runtime.bind_reset_credit(&key.environment, input)
    }
    pub fn reset_credit_binding_current(
        &self,
        binding: &SessionBoundAction<ResetCreditTarget>,
        current: &ResetCreditTarget,
    ) -> bool {
        let ComposerTarget::Thread(key) = &self.target else {
            return false;
        };
        current.environment_id == key.environment
            && self.runtime.reset_credit_binding_current(binding, current)
    }
    pub fn consume_reset_credit(
        &self,
        binding: &SessionBoundAction<ResetCreditTarget>,
        current: &ResetCreditTarget,
    ) -> LocalBoxFuture<'static, Result<ProviderConsumeResetCreditResult, ClientError>> {
        let ComposerTarget::Thread(key) = &self.target else {
            return futures::future::ready(Err(ClientError::EnvironmentMismatch)).boxed_local();
        };
        if current.environment_id != key.environment {
            return futures::future::ready(Err(ClientError::SessionChanged)).boxed_local();
        }
        self.runtime.consume_reset_credit(binding, current)
    }
    pub fn invoke(
        &self,
        notice_id: &str,
        action_id: &str,
    ) -> LocalBoxFuture<'static, Result<BannerOutcome, ClientError>> {
        let this = self.clone();
        let notice_id = notice_id.to_owned();
        let action_id = action_id.to_owned();
        async move {
            if let ComposerTarget::Thread(key) = &this.target
                && let Some(result) =
                    feedback::invoke(&this.runtime, key, &notice_id, &action_id).await
            {
                return result.map(|()| BannerOutcome::Unchanged);
            }
            if !this.snapshot().iter().any(|notice| {
                notice.id == notice_id
                    && (notice.actions.iter().any(|action| action.id == action_id)
                        || action_id == "dismiss" && notice.dismiss_label.is_some())
            }) {
                return Err(ClientError::Cancelled);
            }
            let id = this
                .target
                .environment()
                .ok_or(ClientError::EnvironmentMismatch)?;
            match action_id.as_str() {
                "reconnect" => {
                    this.runtime
                        .set_composer_environment_enabled(id, true)
                        .await?;
                    this.runtime.reconnect(id).await?;
                    Ok(BannerOutcome::Unchanged)
                }
                "disconnect" => {
                    this.runtime
                        .set_composer_environment_enabled(id, false)
                        .await?;
                    Ok(BannerOutcome::NavigateHome)
                }
                "dismiss" => {
                    let update = this
                        .runtime
                        .composer_server_updates()
                        .state(id.clone())
                        .snapshot()
                        .value;
                    if let Some(update) = update {
                        this.dismissals.borrow_mut().dismiss(
                            &update,
                            matches!(
                                update.as_ref(),
                                crate::services::updates::ServerUpdateState::Failed { .. }
                            ),
                        );
                    }
                    this.state.borrow().changes.notify();
                    Ok(BannerOutcome::Unchanged)
                }
                "update" => {
                    let version = this
                        .state
                        .borrow()
                        .client_version
                        .clone()
                        .ok_or(ClientError::Unsupported("client version"))?;
                    this.runtime
                        .update_composer_server(
                            id,
                            t3_contracts::server::ServerSelfUpdateInput {
                                target_version: t3_contracts::base_schemas::TrimmedNonEmptyString(
                                    version,
                                ),
                                channel: None,
                                target_database_migration: None,
                            },
                        )
                        .await?;
                    Ok(BannerOutcome::Unchanged)
                }
                _ => Err(ClientError::Cancelled),
            }
        }
        .boxed_local()
    }
}

fn trimmed(
    value: &Option<Option<t3_contracts::base_schemas::TrimmedNonEmptyString>>,
) -> Option<&str> {
    value
        .as_ref()?
        .as_ref()
        .map(|s| s.0.trim())
        .filter(|s| !s.is_empty())
}

fn limits_usable(limits: &t3_contracts::provider_usage_limits::ServerProviderUsageLimits) -> bool {
    limits
        .unavailable
        .as_ref()
        .and_then(Option::as_ref)
        .is_none()
        && !limits.windows.is_empty()
}

fn checked_at_ms(limits: &t3_contracts::provider_usage_limits::ServerProviderUsageLimits) -> i64 {
    crate::time::epoch_ms(&limits.checked_at.0).unwrap_or(i64::MIN)
}

fn thread_reset_credit_choices(
    config: &t3_contracts::server::ServerConfig,
    environment_id: &crate::types::EnvironmentId,
    instance_id: &t3_contracts::provider_instance::ProviderInstanceId,
    now_ms: i64,
) -> Vec<ResetCreditChoice> {
    use t3_contracts::{provider_usage_limits::ServerProviderUsageLimits, server::ServerProvider};
    let Some(selected) = config
        .providers
        .0
        .iter()
        .find(|p| &p.instance_id == instance_id)
    else {
        return Vec::new();
    };
    let resolver = crate::services::usage::limits::AccountKeyResolver::from_config(config);
    #[derive(Clone, Copy)]
    struct NativeSnapshot<'a> {
        provider: &'a ServerProvider,
        limits: &'a ServerProviderUsageLimits,
    }
    struct MergedNative<'a> {
        usage: NativeSnapshot<'a>,
        credits: Option<NativeSnapshot<'a>>,
    }
    // Match TypeScript `collectProviderUsageLimits`: merge native snapshots of the same account
    // (preferring usable limits, then fresher `checkedAt`; tracking the newest credit report).
    let mut native_by_account =
        BTreeMap::<(String, String, Option<String>), MergedNative<'_>>::new();
    for provider in &config.providers.0 {
        if !provider.enabled
            || !provider.installed
            || !crate::view_logic::provider_readiness::is_provider_available(provider)
            || provider.driver != selected.driver
        {
            continue;
        }
        let Some(Some(limits)) = &provider.usage_limits else {
            continue;
        };
        let snapshot = NativeSnapshot { provider, limits };
        let key = resolver
            .resolve(
                &provider.driver.0,
                trimmed(&provider.auth.email),
                Some(limits),
                trimmed(&provider.auth.workspace_id),
            )
            .map(|(driver, id, ws)| (driver, id, ws.map(str::to_owned)))
            .unwrap_or_else(|| {
                (
                    provider.driver.0.clone(),
                    format!("instance:{}", provider.instance_id.0),
                    None,
                )
            });
        let usable = limits_usable(limits);
        let has_credits = limits
            .reset_credits
            .as_ref()
            .and_then(Option::as_ref)
            .is_some();
        match native_by_account.get_mut(&key) {
            None => {
                native_by_account.insert(
                    key,
                    MergedNative {
                        usage: snapshot,
                        credits: has_credits.then_some(snapshot),
                    },
                );
            }
            Some(previous) => {
                let prev_usable = limits_usable(previous.usage.limits);
                let provider_wins = (usable && !prev_usable)
                    || (usable == prev_usable
                        && checked_at_ms(limits) > checked_at_ms(previous.usage.limits));
                if provider_wins {
                    previous.usage = snapshot;
                }
                if has_credits
                    && previous.credits.is_none_or(|prev_credit| {
                        checked_at_ms(limits) > checked_at_ms(prev_credit.limits)
                    })
                {
                    previous.credits = Some(snapshot);
                }
            }
        }
    }
    let Some(merged) = native_by_account
        .values()
        .find(|entry| entry.usage.provider.instance_id == *instance_id)
    else {
        return Vec::new();
    };
    let provider = merged.usage.provider;
    let key = resolver.resolve(
        &provider.driver.0,
        trimmed(&provider.auth.email),
        Some(merged.usage.limits),
        trimmed(&provider.auth.workspace_id),
    );
    let hub_credits = key.and_then(|provider_key| {
        let sources = config.usage_limit_sources.as_ref()?.as_ref()?;
        let mut best: Option<(
            i64,
            &t3_contracts::provider_usage_limits::UsageLimitSourceSnapshot,
            &t3_contracts::provider_usage_limits::UsageLimitSourceAccount,
        )> = None;
        for source in &sources.0 {
            for account in &source.accounts {
                let Some(account_key) = resolver.resolve(
                    &account.driver.0,
                    trimmed(&account.email),
                    Some(&account.usage_limits),
                    trimmed(&account.workspace_id),
                ) else {
                    continue;
                };
                if account_key != provider_key {
                    continue;
                }
                if account
                    .usage_limits
                    .reset_credits
                    .as_ref()
                    .and_then(Option::as_ref)
                    .is_none()
                    || !limits_usable(&account.usage_limits)
                {
                    continue;
                }
                let at = checked_at_ms(&account.usage_limits);
                if best.is_none_or(|(prev_at, _, _)| at > prev_at) {
                    best = Some((at, source, account));
                }
            }
        }
        best.map(|(_, source, account)| (source, account))
    });
    let show_hub_credits = hub_credits.is_some_and(|(_, account)| {
        merged.credits.is_none_or(|credits| {
            checked_at_ms(&account.usage_limits) > checked_at_ms(credits.limits)
        })
    });
    let shown_credits = if show_hub_credits {
        hub_credits.and_then(|(_, account)| {
            account
                .usage_limits
                .reset_credits
                .as_ref()
                .and_then(Option::as_ref)
        })
    } else {
        merged.credits.and_then(|credits| {
            credits
                .limits
                .reset_credits
                .as_ref()
                .and_then(Option::as_ref)
        })
    };
    let Some(shown_credits) = shown_credits.filter(|credits| credits.available_count > 0) else {
        return Vec::new();
    };
    let input = match hub_credits.and_then(|(source, account)| {
        let credit_id = account
            .usage_limits
            .reset_credits
            .as_ref()?
            .as_ref()?
            .next_credit_id
            .as_ref()?
            .as_ref()?
            .clone();
        Some(
            ProviderConsumeResetCreditInput::UsageLimitSourceConsumeResetCreditInput(
                UsageLimitSourceConsumeResetCreditInput {
                    source_id: source.id.clone(),
                    account_id: account.id.clone(),
                    credit_id,
                },
            ),
        )
    }) {
        Some(hub_input) => hub_input,
        None => ProviderConsumeResetCreditInput::ProviderInstanceConsumeResetCreditInput(
            ProviderInstanceConsumeResetCreditInput {
                instance_id: merged
                    .credits
                    .map_or(provider.instance_id.clone(), |credits| {
                        credits.provider.instance_id.clone()
                    }),
                credit_id: None,
            },
        ),
    };
    reset_credit_choices(shown_credits, environment_id, &input, now_ms, true)
        .into_iter()
        .filter(|choice| choice.available_count > 0)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ClientStore,
        composition::Spawner,
        services::updates::{ServerUpdateStage, ServerUpdateState},
        testing::environment::FakeEnvironment,
        types::{EnvironmentId, ThreadId, ThreadKey},
    };
    use futures::{executor::LocalPool, task::LocalSpawnExt};
    use serde_json::json;
    use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

    #[test]
    fn offline_composer_update_banner_reports_disconnected() {
        let mut pool = LocalPool::new();
        let spawner = pool.spawner();
        let spawn: Spawner = Rc::new(move |task| spawner.spawn_local(task).expect("test task"));
        let server = FakeEnvironment::new("env", spawn.clone());
        server.register("server.updateServer", t3_rpc::CallKind::Unary);
        server.edit_config(|config| {
            config["environment"]["serverVersion"] = json!("1.0.0");
            config["environment"]["capabilities"]["serverSelfUpdate"] = json!("respawn");
        });
        let platform = server.platform();
        let runtime = ClientRuntime::new(
            platform.clone(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        pool.run_until(runtime.pair(server.pairing())).unwrap();
        pool.run_until_stalled();
        let environment = EnvironmentId("env".into());
        let banners = ComposerBannersSession::new(
            runtime.clone(),
            platform,
            ComposerTarget::Thread(ThreadKey {
                environment: environment.clone(),
                thread: ThreadId("thread".into()),
            }),
        );
        banners.state.borrow_mut().client_version = Some("2.0.0".into());
        let update = runtime.composer_server_updates().state(environment.clone());
        assert!(update.finish(
            update.begin(),
            ServerUpdateState::Failed {
                stage: ServerUpdateStage::Downloading,
                from_version: "1.0.0".into(),
                target_version: "2.0.0".into(),
                message: "Download failed".into(),
            },
            0,
            true
        ));

        // The banner still offers Retry while its endpoint and store generation disagree.
        let generation = runtime.store().session_generation(&environment).unwrap();
        runtime.store().disconnect(&environment, generation);
        assert!(
            banners
                .snapshot()
                .iter()
                .any(|notice| notice.actions.iter().any(|action| action.id == "update"))
        );
        let result = pool.run_until(banners.invoke("server-version:env", "update"));

        assert!(
            matches!(result, Err(ClientError::Disconnected)),
            "{result:?}"
        );
        assert!(server.calls("server.updateServer").is_empty());
    }

    #[test]
    fn usage_limit_recovery_scopes_credits_to_thread_instance_and_environment() {
        let mut pool = LocalPool::new();
        let spawner = pool.spawner();
        let spawn: Spawner = Rc::new(move |task| spawner.spawn_local(task).expect("test task"));
        let server = FakeEnvironment::new("env-a", spawn.clone());
        let server_b = FakeEnvironment::at_origin("env-b", "https://other.test", spawn.clone());
        server_b.set_permissions(&[
            "orchestration:read",
            "orchestration:operate",
            "providers:manage",
        ]);
        server_b.register("provider.consumeResetCredit", t3_rpc::CallKind::Unary);
        server_b.reply(
            "provider.consumeResetCredit",
            Ok(json!({"outcome": "reset"})),
        );
        server.platform().fake.advance(1_781_913_600_000); // 2026-06-20T00:00:00Z
        server.set_permissions(&[
            "orchestration:read",
            "orchestration:operate",
            "providers:manage",
        ]);
        server.register("orchestration.dispatchCommand", t3_rpc::CallKind::Unary);
        server.register("provider.consumeResetCredit", t3_rpc::CallKind::Unary);
        server.reply("orchestration.dispatchCommand", Ok(json!({"sequence": 1})));

        server.edit_config(|config| {
            config["providers"] = json!([
                {
                    "instanceId": "claude-a",
                    "driver": "claudeAgent",
                    "enabled": true,
                    "installed": true,
                    "version": "2.1.301",
                    "status": "ready",
                    "auth": {"status": "authenticated", "email": "a@example.invalid"},
                    "checkedAt": "2026-06-20T00:00:00Z",
                    "models": [],
                    "skills": [],
                    "slashCommands": [],
                    "usageLimits": {
                        "checkedAt": "2026-06-20T00:00:00Z",
                        "windows": [{"id":"five_hour","kind":"session","label":"Session","usedPercent":100}],
                        "resetCredits": {
                            "availableCount": 1,
                            "options": [{
                                "creditId": "grant-a",
                                "label": "Session reset",
                                "description": "Clears the 5-hour session window.",
                                "availableCount": 1
                            }]
                        }
                    }
                },
                {
                    "instanceId": "claude-b",
                    "driver": "claudeAgent",
                    "enabled": true,
                    "installed": true,
                    "version": "2.1.301",
                    "status": "ready",
                    "auth": {"status": "authenticated", "email": "b@example.invalid"},
                    "checkedAt": "2026-06-20T00:00:00Z",
                    "models": [],
                    "skills": [],
                    "slashCommands": [],
                    "usageLimits": {
                        "checkedAt": "2026-06-20T00:00:00Z",
                        "windows": [{"id":"five_hour","kind":"session","label":"Session","usedPercent":100}],
                        "resetCredits": {
                            "availableCount": 3,
                            "options": [{
                                "creditId": "grant-b",
                                "label": "Weekly reset",
                                "description": "Clears weekly.",
                                "availableCount": 3
                            }]
                        }
                    }
                }
            ]);
        });

        let platform = server.platform().with_environment(&server_b);
        let runtime = ClientRuntime::new(
            platform.clone(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        pool.run_until(runtime.pair(server.pairing())).unwrap();
        pool.run_until(runtime.pair(server_b.pairing())).unwrap();
        pool.run_until_stalled();

        let environment = EnvironmentId("env-a".into());
        let thread = ThreadId("thread-1".into());
        let session = runtime.store().session_generation(&environment).unwrap();
        let mut proj = crate::testing::environment::projection(
            "thread-1",
            "Rate-limited thread",
            json!([]),
            json!([{
                "id": "err-1",
                "threadId": "thread-1",
                "runId": "run-1",
                "nodeId": "node-1",
                "providerThreadId": null,
                "providerTurnId": null,
                "nativeItemRef": null,
                "parentItemId": null,
                "ordinal": 1,
                "type": "error",
                "status": "failed",
                "title": null,
                "startedAt": "2026-06-20T00:00:00Z",
                "completedAt": null,
                "updatedAt": "2026-06-20T00:00:00Z",
                "failure": {
                    "class": "usage_limit",
                    "message": "Usage limit reached",
                    "code": null,
                    "retryable": null,
                    "resetAt": "2026-06-20T02:00:00Z"
                }
            }]),
        );
        proj["thread"]["providerInstanceId"] = json!("claude-a");
        proj["thread"]["modelSelection"] =
            json!({"instanceId": "claude-a", "model": "claude-haiku-5-5"});
        proj["runs"] = json!([{
            "id": "run-1",
            "threadId": "thread-1",
            "ordinal": 1,
            "providerInstanceId": "claude-a",
            "modelSelection": {"instanceId": "claude-a", "model": "claude-haiku-5-5"},
            "providerThreadId": null,
            "userMessageId": "msg-1",
            "rootNodeId": "node-1",
            "activeAttemptId": null,
            "status": "failed",
            "requestedAt": "2026-06-20T00:00:00Z",
            "startedAt": "2026-06-20T00:00:00Z",
            "completedAt": "2026-06-20T00:00:00Z",
            "checkpointId": null,
            "contextHandoffId": null
        }]);
        let projection: t3_contracts::orchestration_v2::OrchestrationV2ThreadProjection =
            serde_json::from_value(proj).expect("valid thread projection");
        let key = ThreadKey {
            environment: environment.clone(),
            thread: thread.clone(),
        };
        runtime.store().update_thread(&key, session, |state| {
            state.projection = Some(Rc::new(projection));
            true
        });

        let banners = ComposerBannersSession::new(
            runtime.clone(),
            platform,
            ComposerTarget::Thread(ThreadKey {
                environment: environment.clone(),
                thread,
            }),
        );
        let state = banners
            .usage_limit_recovery()
            .expect("usage limit recovery projected");
        assert!(state.can_schedule);
        assert!(state.can_redeem_credit);
        assert_eq!(state.reset_credits.len(), 1);
        assert_eq!(state.reset_credits[0].key, "grant-a");
        assert!(matches!(
            state.reset_credits[0].input,
            ProviderConsumeResetCreditInput::ProviderInstanceConsumeResetCreditInput(ref inst)
                if inst.instance_id.0 == "claude-a"
                    && inst.credit_id.as_ref().and_then(Option::as_ref).map(|s| s.0.as_str()) == Some("grant-a")
        ));

        // Cross-environment redemption target is refused without making any RPC, even when the
        // binding itself was validly minted on the other live environment (N20).
        let foreign_binding = runtime
            .bind_reset_credit(
                &EnvironmentId("env-b".into()),
                state.reset_credits[0].input.clone(),
            )
            .expect("bind on env-b");
        let foreign = ResetCreditTarget {
            environment_id: EnvironmentId("env-b".into()),
            input: state.reset_credits[0].input.clone(),
        };
        let err = pool
            .run_until(banners.consume_reset_credit(&foreign_binding, &foreign))
            .unwrap_err();
        assert!(matches!(err, ClientError::SessionChanged));
        assert!(server.calls("provider.consumeResetCredit").is_empty());
        assert!(server_b.calls("provider.consumeResetCredit").is_empty());

        // Auto-resume dispatches thread.metadata.update with limitRecovery.
        pool.run_until(
            banners.update_limit_recovery(OrchestrationV2LimitRecoveryUpdate {
                run_id: state.run_id,
                reset_at: WireDateTime("2026-06-20T02:00:00Z".into()),
                auto_resume: Some(Some(true)),
                snooze: None,
            }),
        )
        .expect("update limit recovery");
        let calls = server.calls("orchestration.dispatchCommand");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["type"], "thread.metadata.update");
        assert_eq!(calls[0]["limitRecovery"]["autoResume"], true);
    }

    #[test]
    fn thread_reset_credit_choices_follows_strict_account_key_resolution() {
        let pool = LocalPool::new();
        let spawner = pool.spawner();
        let spawn: Spawner = Rc::new(move |task| spawner.spawn_local(task).expect("test task"));
        let server = FakeEnvironment::new("env-a", spawn);
        let mut base = serde_json::Value::Null;
        server.edit_config(|c| {
            base = c.clone();
        });
        let env = EnvironmentId("env-a".into());
        let now_ms = 1_800_000_000_000_i64;
        let hub_account = |id: &str,
                           email: Option<&str>,
                           ws: Option<&str>,
                           fp: Option<&str>,
                           credit: Option<&str>| {
            json!({
                "id": id,
                "driver": "codex",
                "email": email,
                "workspaceId": ws,
                "usageLimits": {
                    "checkedAt": "2026-06-20T00:00:00Z",
                    "credentialFingerprint": fp,
                    "windows": [{"id":"five_hour","kind":"session","label":"Session","usedPercent":100}],
                    "resetCredits": credit.map(|c| json!({
                        "availableCount": 1,
                        "nextCreditId": c,
                    })),
                }
            })
        };
        let provider_json = |id: &str,
                             email: Option<&str>,
                             ws: Option<&str>,
                             fp: Option<&str>,
                             credit: Option<&str>| {
            json!({
                "instanceId": id,
                "driver": "codex",
                "displayName": id,
                "enabled": true,
                "installed": true,
                "version": "1.0.0",
                "status": "ready",
                "auth": {
                    "status": "authenticated",
                    "email": email,
                    "workspaceId": ws,
                },
                "checkedAt": "2026-06-20T00:00:00Z",
                "models": [],
                "skills": [],
                "slashCommands": [],
                "usageLimits": {
                    "checkedAt": "2026-06-20T00:00:00Z",
                    "credentialFingerprint": fp,
                    "windows": [{"id":"five_hour","kind":"session","label":"Session","usedPercent":100}],
                    "resetCredits": credit.map(|c| json!({
                        "availableCount": 1,
                        "nextCreditId": c,
                    })),
                }
            })
        };

        // 1. Finding 3: provider without workspace_id when same email spans 2 workspaces on hub
        //    must NOT match a hub workspace — falls back to provider's own instance credit.
        let mut cfg = base.clone();
        cfg["providers"] = json!([
            provider_json(
                "codex-a",
                Some("me@example.com"),
                None,
                Some("fp-shared"),
                Some("inst-credit")
            ),
            provider_json(
                "codex-b",
                Some("other@example.com"),
                Some("ws-b"),
                None,
                Some("inst-b")
            ),
        ]);
        cfg["usageLimitSources"] = json!([{
            "id": "hub-1",
            "kind": "cliproxy",
            "label": "Hub",
            "checkedAt": "2026-06-20T00:00:00Z",
            "accounts": [
                hub_account("personal.json", Some("me@example.com"), Some("ws-personal"), None, Some("personal-credit")),
                hub_account("team.json", Some("me@example.com"), Some("ws-team"), None, Some("team-credit")),
            ]
        }]);
        let config: t3_contracts::server::ServerConfig = serde_json::from_value(cfg).unwrap();
        let choices = thread_reset_credit_choices(
            &config,
            &env,
            &t3_contracts::provider_instance::ProviderInstanceId("codex-a".into()),
            now_ms,
        );
        assert_eq!(choices.len(), 1);
        assert!(
            matches!(
                &choices[0].input,
                ProviderConsumeResetCreditInput::ProviderInstanceConsumeResetCreditInput(inst)
                    if inst.instance_id.0 == "codex-a"
            ),
            "ambiguous multi-workspace hub match must fall back to instance, got {:?}",
            choices[0].input
        );

        // 2. N21: requesting a non-first instance ("codex-b") selects codex-b, not codex-a.
        let choices_b = thread_reset_credit_choices(
            &config,
            &env,
            &t3_contracts::provider_instance::ProviderInstanceId("codex-b".into()),
            now_ms,
        );
        assert_eq!(choices_b.len(), 1);
        assert!(matches!(
            &choices_b[0].input,
            ProviderConsumeResetCreditInput::ProviderInstanceConsumeResetCreditInput(inst)
                if inst.instance_id.0 == "codex-b"
        ));

        // 3. Different emails sharing credentialFingerprint must NOT match hub (email takes priority).
        let mut diff_email = base.clone();
        diff_email["providers"] = json!([provider_json(
            "codex-a",
            Some("alice@example.com"),
            None,
            Some("fp-same"),
            None,
        )]);
        diff_email["usageLimitSources"] = json!([{
            "id": "hub-1",
            "kind": "cliproxy",
            "label": "Hub",
            "checkedAt": "2026-06-20T00:00:00Z",
            "accounts": [hub_account(
                "bob.json",
                Some("bob@example.com"),
                None,
                Some("fp-same"),
                Some("bob-credit"),
            )]
        }]);
        let config_diff: t3_contracts::server::ServerConfig =
            serde_json::from_value(diff_email).unwrap();
        assert!(
            thread_reset_credit_choices(
                &config_diff,
                &env,
                &t3_contracts::provider_instance::ProviderInstanceId("codex-a".into()),
                now_ms,
            )
            .is_empty(),
            "N23 / Finding 3: mismatched emails must not match via fingerprint"
        );

        // 4. N22: explicit workspace mismatch must NOT match hub.
        let mut ws_mismatch = base.clone();
        ws_mismatch["providers"] = json!([provider_json(
            "codex-a",
            Some("me@example.com"),
            Some("ws-personal"),
            None,
            None,
        )]);
        ws_mismatch["usageLimitSources"] = json!([{
            "id": "hub-1",
            "kind": "cliproxy",
            "label": "Hub",
            "checkedAt": "2026-06-20T00:00:00Z",
            "accounts": [hub_account(
                "team.json",
                Some("me@example.com"),
                Some("ws-team"),
                None,
                Some("team-credit"),
            )]
        }]);
        let config_ws: t3_contracts::server::ServerConfig =
            serde_json::from_value(ws_mismatch).unwrap();
        assert!(
            thread_reset_credit_choices(
                &config_ws,
                &env,
                &t3_contracts::provider_instance::ProviderInstanceId("codex-a".into()),
                now_ms,
            )
            .is_empty(),
            "N22: different workspace IDs must not match"
        );

        // 5. Unambiguous single-workspace hub + provider without workspace_id DOES match hub.
        let mut single_ws = base;
        single_ws["providers"] = json!([provider_json(
            "codex-a",
            Some("me@example.com"),
            None,
            None,
            None,
        )]);
        single_ws["usageLimitSources"] = json!([{
            "id": "hub-1",
            "kind": "cliproxy",
            "label": "Hub",
            "checkedAt": "2026-06-20T00:00:00Z",
            "accounts": [hub_account(
                "only.json",
                Some("me@example.com"),
                Some("ws-only"),
                None,
                Some("only-credit"),
            )]
        }]);
        let config_single: t3_contracts::server::ServerConfig =
            serde_json::from_value(single_ws).unwrap();
        let matched = thread_reset_credit_choices(
            &config_single,
            &env,
            &t3_contracts::provider_instance::ProviderInstanceId("codex-a".into()),
            now_ms,
        );
        assert_eq!(matched.len(), 1);
        assert!(matches!(
            &matched[0].input,
            ProviderConsumeResetCreditInput::UsageLimitSourceConsumeResetCreditInput(src)
                if src.account_id.0 == "only.json" && src.credit_id.0 == "only-credit"
        ));
    }

    #[test]
    fn thread_reset_credit_choices_matches_ts_collect_provider_usage_limits_parity_cases() {
        let pool = LocalPool::new();
        let spawner = pool.spawner();
        let spawn: Spawner = Rc::new(move |task| spawner.spawn_local(task).expect("test task"));
        let server = FakeEnvironment::new("env-a", spawn);
        let mut base = serde_json::Value::Null;
        server.edit_config(|c| {
            base = c.clone();
        });
        let env = EnvironmentId("env-a".into());
        let now_ms = crate::time::epoch_ms("2026-06-20T03:00:00Z").unwrap();
        let t0 = "2026-06-20T00:00:00Z";
        let t1 = "2026-06-20T01:00:00Z";
        let t2 = "2026-06-20T02:00:00Z";
        let win = json!([{"id":"five_hour","kind":"session","label":"Session","usedPercent":100}]);

        let mk_prov = |id: &str,
                       enabled: bool,
                       email: Option<&str>,
                       ws: Option<&str>,
                       fp: Option<&str>,
                       checked_at: &str,
                       credits: Option<serde_json::Value>| {
            let mut ul = json!({"checkedAt": checked_at, "windows": win});
            if let Some(c) = credits {
                ul["resetCredits"] = c;
            }
            if let Some(fp) = fp {
                ul["credentialFingerprint"] = json!(fp);
            }
            let mut auth = json!({"status": "authenticated"});
            if let Some(e) = email {
                auth["email"] = json!(e);
            }
            if let Some(w) = ws {
                auth["workspaceId"] = json!(w);
            }
            json!({
                "instanceId": id,
                "driver": "codex",
                "displayName": id,
                "enabled": enabled,
                "installed": true,
                "version": "1.0.0",
                "status": if enabled { "ready" } else { "disabled" },
                "auth": auth,
                "checkedAt": t0,
                "models": [],
                "skills": [],
                "slashCommands": [],
                "usageLimits": ul,
            })
        };
        let mk_hub = |id: &str,
                      email: Option<&str>,
                      ws: Option<&str>,
                      fp: Option<&str>,
                      checked_at: &str,
                      credits: Option<serde_json::Value>,
                      unavailable: Option<&str>,
                      windows: serde_json::Value| {
            let mut ul = json!({"checkedAt": checked_at, "windows": windows});
            if let Some(c) = credits {
                ul["resetCredits"] = c;
            }
            if let Some(fp) = fp {
                ul["credentialFingerprint"] = json!(fp);
            }
            if let Some(reason) = unavailable {
                ul["unavailable"] = json!({"reason": reason});
            }
            let mut acc = json!({"id": id, "driver": "codex", "usageLimits": ul});
            if let Some(e) = email {
                acc["email"] = json!(e);
            }
            if let Some(w) = ws {
                acc["workspaceId"] = json!(w);
            }
            acc
        };
        let eval = |providers: serde_json::Value, accounts: serde_json::Value| -> String {
            let mut cfg = base.clone();
            cfg["providers"] = providers;
            cfg["usageLimitSources"] = json!([{
                "id": "hub",
                "kind": "cliproxy",
                "label": "Hub",
                "checkedAt": t0,
                "accounts": accounts,
            }]);
            let config: t3_contracts::server::ServerConfig = serde_json::from_value(cfg).unwrap();
            let choices = thread_reset_credit_choices(
                &config,
                &env,
                &t3_contracts::provider_instance::ProviderInstanceId("codex-a".into()),
                now_ms,
            );
            match choices.first() {
                None => "none".into(),
                Some(c) => match &c.input {
                    ProviderConsumeResetCreditInput::UsageLimitSourceConsumeResetCreditInput(s) => {
                        format!("hub:{}:{}", s.account_id.0, s.credit_id.0)
                    }
                    ProviderConsumeResetCreditInput::ProviderInstanceConsumeResetCreditInput(i) => {
                        format!("instance:{}", i.instance_id.0)
                    }
                },
            }
        };

        let cases: Vec<(&str, serde_json::Value, serde_json::Value, &str)> = vec![
            // 1. Native refreshed to 0 credits (T1) beats stale hub credit (T0) -> none.
            (
                "native-newer-zero_hub-stale-credit",
                json!([mk_prov(
                    "codex-a",
                    true,
                    Some("a@x.invalid"),
                    None,
                    None,
                    t1,
                    Some(json!({"availableCount": 0}))
                )]),
                json!([mk_hub(
                    "h1",
                    Some("a@x.invalid"),
                    None,
                    None,
                    t0,
                    Some(json!({"availableCount": 1, "nextCreditId": "credit-stale"})),
                    None,
                    win.clone()
                )]),
                "none",
            ),
            // 2. Native newer credit (T1) + older hub credit (T0) -> still routes via hub to clear cooldown.
            (
                "native-newer-credit_hub-older-credit",
                json!([mk_prov(
                    "codex-a",
                    true,
                    Some("a@x.invalid"),
                    None,
                    None,
                    t1,
                    Some(json!({"availableCount": 1, "nextCreditId": "native-next"}))
                )]),
                json!([mk_hub(
                    "h1",
                    Some("a@x.invalid"),
                    None,
                    None,
                    t0,
                    Some(json!({"availableCount": 1, "nextCreditId": "credit-older"})),
                    None,
                    win.clone()
                )]),
                "hub:h1:credit-older",
            ),
            // 3. Hub report with probeFailed is unusable even if it carries a credit -> none.
            (
                "hub-probe-failed-with-credit",
                json!([mk_prov(
                    "codex-a",
                    true,
                    Some("a@x.invalid"),
                    None,
                    None,
                    t0,
                    None
                )]),
                json!([mk_hub(
                    "h1",
                    Some("a@x.invalid"),
                    None,
                    None,
                    t1,
                    Some(json!({"availableCount": 1, "nextCreditId": "credit-unusable"})),
                    Some("probeFailed"),
                    win.clone()
                )]),
                "none",
            ),
            // 4. Hub newest report (T2) has 0 credits, older report (T0) has 1 -> none.
            (
                "hub-newest-zero_hub-older-credit",
                json!([mk_prov(
                    "codex-a",
                    true,
                    Some("a@x.invalid"),
                    None,
                    None,
                    t0,
                    None
                )]),
                json!([
                    mk_hub(
                        "h-old",
                        Some("a@x.invalid"),
                        None,
                        None,
                        t0,
                        Some(json!({"availableCount": 1, "nextCreditId": "credit-old"})),
                        None,
                        win.clone()
                    ),
                    mk_hub(
                        "h-new",
                        Some("a@x.invalid"),
                        None,
                        None,
                        t2,
                        Some(json!({"availableCount": 0})),
                        None,
                        win.clone()
                    ),
                ]),
                "none",
            ),
            // 5. Ambiguous two workspaces -> none.
            (
                "ambiguous-two-workspaces",
                json!([mk_prov(
                    "codex-a",
                    true,
                    Some("a@x.invalid"),
                    None,
                    None,
                    t0,
                    None
                )]),
                json!([
                    mk_hub(
                        "team",
                        Some("a@x.invalid"),
                        Some("ws-team"),
                        None,
                        t1,
                        Some(json!({"availableCount": 1, "nextCreditId": "credit-team"})),
                        None,
                        win.clone()
                    ),
                    mk_hub(
                        "personal",
                        Some("a@x.invalid"),
                        Some("ws-personal"),
                        None,
                        t1,
                        Some(json!({"availableCount": 1, "nextCreditId": "credit-personal"})),
                        None,
                        win.clone()
                    ),
                ]),
                "none",
            ),
            // 6. Single known workspace + case-insensitive email (kills Z11).
            (
                "known-single-workspace",
                json!([mk_prov(
                    "codex-a",
                    true,
                    Some("a@x.invalid"),
                    None,
                    None,
                    t0,
                    None
                )]),
                json!([mk_hub(
                    "team",
                    Some("A@X.invalid"),
                    Some("ws-team"),
                    None,
                    t1,
                    Some(json!({"availableCount": 1, "nextCreditId": "credit-team"})),
                    None,
                    win.clone()
                )]),
                "hub:team:credit-team",
            ),
            // 7. Workspace mismatch -> none.
            (
                "workspace-mismatch",
                json!([mk_prov(
                    "codex-a",
                    true,
                    Some("a@x.invalid"),
                    Some("ws-1"),
                    None,
                    t0,
                    None
                )]),
                json!([mk_hub(
                    "other",
                    Some("a@x.invalid"),
                    Some("ws-2"),
                    None,
                    t1,
                    Some(json!({"availableCount": 1, "nextCreditId": "credit-other"})),
                    None,
                    win.clone()
                )]),
                "none",
            ),
            // 8. Email beats credentialFingerprint -> none.
            (
                "email-beats-fingerprint",
                json!([mk_prov(
                    "codex-a",
                    true,
                    Some("a@x.invalid"),
                    None,
                    Some("fp-1"),
                    t0,
                    None
                )]),
                json!([mk_hub(
                    "other",
                    Some("b@x.invalid"),
                    None,
                    Some("fp-1"),
                    t1,
                    Some(json!({"availableCount": 1, "nextCreditId": "credit-other"})),
                    None,
                    win.clone()
                )]),
                "none",
            ),
            // 9. Fingerprint-only match -> hub.
            (
                "fingerprint-only",
                json!([mk_prov("codex-a", true, None, None, Some("fp-1"), t0, None)]),
                json!([mk_hub(
                    "same",
                    None,
                    None,
                    Some("fp-1"),
                    t1,
                    Some(json!({"availableCount": 1, "nextCreditId": "credit-fp"})),
                    None,
                    win.clone()
                )]),
                "hub:same:credit-fp",
            ),
            // 10. Disabled provider's workspace is ignored (kills Z10).
            (
                "disabled-provider-workspace-ignored",
                json!([
                    mk_prov("codex-a", true, Some("a@x.invalid"), None, None, t0, None),
                    mk_prov(
                        "codex-off",
                        false,
                        Some("a@x.invalid"),
                        Some("ws-9"),
                        None,
                        t0,
                        None
                    ),
                ]),
                json!([mk_hub(
                    "team",
                    Some("a@x.invalid"),
                    Some("ws-team"),
                    None,
                    t1,
                    Some(json!({"availableCount": 1, "nextCreditId": "credit-team"})),
                    None,
                    win.clone()
                )]),
                "hub:team:credit-team",
            ),
            // 11. Sibling instance of same account is newer and spent -> none.
            (
                "sibling-instance-spent-newer",
                json!([
                    mk_prov(
                        "codex-a",
                        true,
                        Some("a@x.invalid"),
                        None,
                        None,
                        t0,
                        Some(json!({"availableCount": 1, "nextCreditId": "native-next"}))
                    ),
                    mk_prov(
                        "codex-b",
                        true,
                        Some("a@x.invalid"),
                        None,
                        None,
                        t2,
                        Some(json!({"availableCount": 0}))
                    ),
                ]),
                json!([mk_hub(
                    "h1",
                    Some("a@x.invalid"),
                    None,
                    None,
                    t1,
                    Some(json!({"availableCount": 1, "nextCreditId": "credit-stale"})),
                    None,
                    win.clone()
                )]),
                "none",
            ),
            // 12. Two usable hub credit reports: newest checkedAt wins (kills Z12).
            (
                "hub-newest-credit-wins",
                json!([mk_prov(
                    "codex-a",
                    true,
                    Some("a@x.invalid"),
                    None,
                    None,
                    t0,
                    None
                )]),
                json!([
                    mk_hub(
                        "h-old",
                        Some("a@x.invalid"),
                        None,
                        None,
                        t0,
                        Some(json!({"availableCount": 1, "nextCreditId": "credit-old"})),
                        None,
                        win.clone()
                    ),
                    mk_hub(
                        "h-new",
                        Some("a@x.invalid"),
                        None,
                        None,
                        t2,
                        Some(json!({"availableCount": 1, "nextCreditId": "credit-new"})),
                        None,
                        win.clone()
                    ),
                ]),
                "hub:h-new:credit-new",
            ),
            // 13. Hub report with empty windows has a limitsNotice ("No limits reported.") -> none.
            (
                "hub-empty-windows-unusable",
                json!([mk_prov(
                    "codex-a",
                    true,
                    Some("a@x.invalid"),
                    None,
                    None,
                    t0,
                    None
                )]),
                json!([mk_hub(
                    "h1",
                    Some("a@x.invalid"),
                    None,
                    None,
                    t1,
                    Some(json!({"availableCount": 1, "nextCreditId": "credit-empty"})),
                    None,
                    json!([])
                )]),
                "none",
            ),
            // 14. Newer sibling instance takes over account usage even without a resetCredits block.
            (
                "sibling-instance-newer-no-credits",
                json!([
                    mk_prov(
                        "codex-a",
                        true,
                        Some("a@x.invalid"),
                        None,
                        None,
                        t0,
                        Some(json!({"availableCount": 1, "nextCreditId": "native-next"}))
                    ),
                    mk_prov("codex-b", true, Some("a@x.invalid"), None, None, t2, None),
                ]),
                json!([]),
                "none",
            ),
        ];

        for (name, providers, accounts, expected) in cases {
            assert_eq!(
                eval(providers, accounts),
                expected,
                "TS parity mismatch for case {name}"
            );
        }
    }

    #[test]
    fn thread_reset_credit_choices_matches_ts_oracle_on_4000_generated_cases() {
        // Matches `tests/banner_reset_credits_oracle.ts` bit-for-bit using xorshift32.
        struct Rng(u32);
        impl Rng {
            fn next_u32(&mut self) -> u32 {
                let mut x = self.0;
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                self.0 = x;
                x
            }
            fn chance(&mut self, num: u32, den: u32) -> bool {
                (self.next_u32() % den) < num
            }
            fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
                &items[(self.next_u32() as usize) % items.len()]
            }
        }

        const TS: &[&str] = &[
            "2026-06-20T00:00:00Z",
            "2026-06-20T01:00:00Z",
            "2026-06-20T02:00:00Z",
        ];
        const TS_ALT: &[&str] = &[
            "2026-06-20T00:00:00.000Z",
            "2026-06-20T02:00:00+01:00",
            "2026-06-20T03:00:00.500+01:00",
        ];
        const EMAILS: &[Option<&str>] = &[
            None,
            Some("a@x.invalid"),
            Some("A@X.invalid"),
            Some("b@x.invalid"),
        ];
        const WS: &[Option<&str>] = &[None, None, Some("ws-1"), Some("ws-2")];
        const COUNTS: &[u64] = &[0, 1, 1, 2];
        const CREDIT_IDS: &[&str] = &["cr-1", "cr-2", "cr-3"];
        const FPS: &[&str] = &["fp-1", "fp-2"];
        const EXTRA_COUNTS: &[usize] = &[0, 0, 1, 2];
        const SOURCE_COUNTS: &[usize] = &[0, 1, 1, 2];
        const ACCOUNT_COUNTS: &[usize] = &[0, 1, 2, 3];

        let stamp = |rng: &mut Rng| -> &'static str {
            let idx = (rng.next_u32() as usize) % TS.len();
            if rng.chance(1, 5) {
                TS_ALT[idx]
            } else {
                TS[idx]
            }
        };
        let win =
            json!([{"id": "five_hour", "kind": "session", "label": "Session", "usedPercent": 100}]);
        let gen_limits = |rng: &mut Rng| -> serde_json::Value {
            let checked_at = stamp(rng);
            let windows = if rng.chance(9, 10) {
                win.clone()
            } else {
                json!([])
            };
            let mut d = json!({"checkedAt": checked_at, "windows": windows});
            if rng.chance(3, 4) {
                let count = *rng.pick(COUNTS);
                let mut c = json!({"availableCount": count});
                if rng.chance(7, 10) {
                    c["nextCreditId"] = json!(*rng.pick(CREDIT_IDS));
                }
                d["resetCredits"] = c;
            }
            if rng.chance(2, 5) {
                d["credentialFingerprint"] = json!(*rng.pick(FPS));
            }
            let u = rng.next_u32() % 100;
            if u < 12 {
                d["unavailable"] = json!({"reason": "probeFailed"});
            } else if u < 20 {
                d["unavailable"] = json!({"reason": "unsupported"});
            }
            d
        };
        let gen_provider = |rng: &mut Rng, iid: &str, first: bool| -> serde_json::Value {
            let enabled = if first {
                rng.chance(9, 10)
            } else {
                rng.chance(85, 100)
            };
            let mut auth = json!({"status": "authenticated"});
            if let Some(email) = *rng.pick(EMAILS) {
                auth["email"] = json!(email);
            }
            if let Some(ws) = *rng.pick(WS) {
                auth["workspaceId"] = json!(ws);
            }
            let driver = if first || rng.chance(9, 10) {
                "codex"
            } else {
                "claudeAgent"
            };
            let installed = rng.chance(93, 100);
            let mut p = json!({
                "instanceId": iid,
                "driver": driver,
                "displayName": iid,
                "enabled": enabled,
                "installed": installed,
                "version": "1.0.0",
                "status": if enabled { "ready" } else { "disabled" },
                "auth": auth,
                "checkedAt": TS[0],
                "models": [],
                "skills": [],
                "slashCommands": [],
            });
            if rng.chance(1, 10) {
                p["availability"] = json!("unavailable");
            }
            if rng.chance(95, 100) {
                p["usageLimits"] = gen_limits(rng);
            }
            p
        };
        let gen_account = |rng: &mut Rng, aid: String| -> serde_json::Value {
            let driver = if rng.chance(9, 10) {
                "codex"
            } else {
                "claudeAgent"
            };
            let limits = gen_limits(rng);
            let mut a = json!({"id": aid, "driver": driver, "usageLimits": limits});
            if let Some(email) = *rng.pick(EMAILS) {
                a["email"] = json!(email);
            }
            if let Some(ws) = *rng.pick(WS) {
                a["workspaceId"] = json!(ws);
            }
            a
        };

        let expected: Vec<&str> = include_str!("banner_reset_credits_oracle.txt")
            .lines()
            .collect();
        assert_eq!(expected.len(), 4000, "oracle must contain 4,000 TS cases");

        let pool = LocalPool::new();
        let spawner = pool.spawner();
        let spawn: Spawner = Rc::new(move |task| spawner.spawn_local(task).expect("test task"));
        let server = FakeEnvironment::new("env-a", spawn);
        let mut base = serde_json::Value::Null;
        server.edit_config(|c| {
            base = c.clone();
        });
        let env = EnvironmentId("env-a".into());
        let now_ms = crate::time::epoch_ms("2026-06-20T03:00:00Z").unwrap();
        let target_id = t3_contracts::provider_instance::ProviderInstanceId("codex-a".into());

        let mut rng = Rng(0x517c_c1b7);
        let mut mismatches = Vec::new();
        for (idx, expected_offer) in expected.iter().enumerate() {
            let mut providers = vec![gen_provider(&mut rng, "codex-a", true)];
            let extra = *rng.pick(EXTRA_COUNTS);
            for e in 0..extra {
                providers.push(gen_provider(
                    &mut rng,
                    if e == 0 { "codex-b" } else { "codex-c" },
                    false,
                ));
            }
            let num_sources = *rng.pick(SOURCE_COUNTS);
            let mut sources = Vec::with_capacity(num_sources);
            for s in 0..num_sources {
                let num_accounts = *rng.pick(ACCOUNT_COUNTS);
                let mut accounts = Vec::with_capacity(num_accounts);
                for k in 0..num_accounts {
                    accounts.push(gen_account(&mut rng, format!("h{s}-{k}")));
                }
                sources.push(json!({
                    "id": format!("hub{s}"),
                    "kind": "cliproxy",
                    "label": format!("Hub{s}"),
                    "checkedAt": TS[0],
                    "accounts": accounts,
                }));
            }
            let mut cfg = base.clone();
            cfg["providers"] = json!(providers);
            cfg["usageLimitSources"] = json!(sources);
            let config: t3_contracts::server::ServerConfig = serde_json::from_value(cfg).unwrap();
            let choices = thread_reset_credit_choices(&config, &env, &target_id, now_ms);
            let actual = match choices.first() {
                None => "none".to_owned(),
                Some(c) => match &c.input {
                    ProviderConsumeResetCreditInput::UsageLimitSourceConsumeResetCreditInput(s) => {
                        format!("hub:{}:{}", s.account_id.0, s.credit_id.0)
                    }
                    ProviderConsumeResetCreditInput::ProviderInstanceConsumeResetCreditInput(i) => {
                        format!("instance:{}", i.instance_id.0)
                    }
                },
            };
            if actual != *expected_offer && mismatches.len() < 10 {
                mismatches.push(format!("case {idx}: ts={expected_offer} rust={actual}"));
            }
        }
        assert!(
            mismatches.is_empty(),
            "TS/Rust banner parity mismatches (first {}): {}",
            mismatches.len(),
            mismatches.join("; ")
        );
    }
}
