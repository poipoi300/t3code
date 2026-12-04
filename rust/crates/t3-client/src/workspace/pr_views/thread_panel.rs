//! Thread Details actions and preferences shared by the workspace clients.

use futures::{FutureExt, future::LocalBoxFuture};
use serde_json::{Value, json};
use t3_contracts::{
    auth::AuthEnvironmentScope,
    base_schemas::TrimmedNonEmptyString,
    composer_context::{PullRequestContextMetadata, PullRequestContextMetadataState},
    environment::ExecutionEnvironmentCapabilities,
    git::{
        GitPreparePullRequestThreadInput, GitPreparePullRequestThreadMode,
        GitPreparePullRequestThreadResult,
    },
    orchestration_v2::OrchestrationV2ThreadShell,
    pull_request::*,
    rpc::{WsGitPreparePullRequestThreadRpc, WsPullRequestsChecksRpc, WsPullRequestsRunActionRpc},
    thread_pull_request::{ThreadPullRequestLinkSource, ThreadPullRequestSnapshot},
};

use super::super::handoff::{self, Findings, Handoff, HandoffText};
use crate::{
    ClientError,
    composition::ClientRuntime,
    navigation::pull_request_links::{PullRequestLinkProject, parse_pull_request_reference},
    platform::Platform,
    rpc::{RpcCallError, RpcEndpoint, SessionEndpoint},
    state::pull_requests::{legacy_key, normalize_key, parsed_key},
    thread_views::composer::{draft_service::ComposerDraftService, web_models, web_sessions},
    types::{EnvironmentId, ThreadKey},
    workspace::ProjectKey,
};

pub fn should_open_proactively(
    enabled: bool,
    hydrated: bool,
    embedded: bool,
    plan_sheet: bool,
    observed_revision: u64,
    current_revision: u64,
) -> bool {
    enabled && hydrated && !embedded && !plan_sheet && observed_revision == current_revision
}

pub fn supports_pull_request_detail(capabilities: &ExecutionEnvironmentCapabilities) -> bool {
    // The Rust server advertises its pull-requests feature through linkedThreadRefreshes.
    capabilities
        .pull_requests
        .or(capabilities.linked_thread_refreshes)
        == Some(true)
}

pub fn should_open_pull_request_in_app(enabled: bool, modified: bool, has_target: bool) -> bool {
    enabled && !modified && has_target
}

#[derive(Clone, Debug, PartialEq)]
pub struct PanelPullRequest {
    pub reference: PullRequestRef,
    pub url: String,
    pub snapshot: Option<ThreadPullRequestSnapshot>,
}

pub fn checkout_reference(
    project: &ProjectKey,
    repository: Option<&PullRequestLinkProject>,
    raw: &str,
) -> Option<PullRequestRef> {
    let parsed = parse_pull_request_reference(raw)?;
    let (host, repository, number) = match parsed_key(&parsed) {
        Some((key, _)) => (key.host, key.repository, key.number),
        None => {
            let repository = repository?;
            (
                TrimmedNonEmptyString(repository.host.clone()),
                TrimmedNonEmptyString(repository.repository.clone()),
                parsed.parse().ok()?,
            )
        }
    };
    Some(request_reference(
        project.project.clone(),
        host,
        repository,
        number,
    ))
}

fn request_reference(
    project_id: crate::types::ProjectId,
    host: TrimmedNonEmptyString,
    repository: TrimmedNonEmptyString,
    number: u64,
) -> PullRequestRef {
    PullRequestRef {
        project_id,
        host: Some(Some(host)),
        repository,
        number,
        expected_account_id: None,
        allow_stale: Some(Some(false)),
    }
}

pub fn thread_rows(thread: &OrchestrationV2ThreadShell) -> Vec<PanelPullRequest> {
    let mut links = Vec::new();
    if let Some(Some(visible)) = &thread.pull_requests {
        links.extend(
            visible
                .iter()
                .filter(|link| link.source != ThreadPullRequestLinkSource::StackDismissed),
        );
        let current = links.iter().enumerate().min_by_key(|(_, link)| {
            let open = link
                .snapshot
                .as_ref()
                .is_none_or(|snapshot| snapshot.state == PullRequestState::Open);
            let date = if open {
                &link.linked_at
            } else {
                link.snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.updated_at.as_ref())
                    .unwrap_or(&link.linked_at)
            };
            (
                !open,
                std::cmp::Reverse(crate::time::epoch_ms(&date.0).unwrap_or(0)),
            )
        });
        if let Some((index, _)) = current {
            let first = links.remove(index);
            // Expanded rows keep their existing order until stack-chain ordering is ported.
            links.sort_by(|left, right| {
                let rank = |state: Option<&ThreadPullRequestSnapshot>| match state.map(|s| &s.state)
                {
                    Some(PullRequestState::Open) => 0,
                    None => 1,
                    _ => 2,
                };
                rank(left.snapshot.as_ref())
                    .cmp(&rank(right.snapshot.as_ref()))
                    .then_with(|| right.linked_at.0.cmp(&left.linked_at.0))
            });
            links.insert(0, first);
        }
    }
    if !links.is_empty() {
        return links
            .into_iter()
            .map(|link| {
                let key = normalize_key(link);
                PanelPullRequest {
                    reference: request_reference(
                        thread.project_id.clone(),
                        key.host,
                        key.repository,
                        key.number,
                    ),
                    url: link.url.0.clone(),
                    snapshot: link.snapshot.clone(),
                }
            })
            .collect();
    }
    let legacy = if thread.pull_requests.is_none() {
        thread.linked_pull_request.as_ref().and_then(Option::as_ref)
    } else {
        None
    };
    legacy
        .or(thread.branch_pull_request.as_ref().and_then(Option::as_ref))
        .map(|link| {
            let key = legacy_key(link);
            PanelPullRequest {
                reference: request_reference(
                    link.project_id.clone(),
                    key.host,
                    key.repository,
                    key.number,
                ),
                url: link.url.0.clone(),
                snapshot: None,
            }
        })
        .into_iter()
        .collect()
}

pub fn apply_check_result(detail: &mut PullRequestDetail, checks: PullRequestChecks) {
    if let (Some(Some(detail_at)), Some(Some(checks_at))) =
        (&detail.observed_at, &checks.observed_at)
        && checks_at.value() < detail_at.value()
    {
        return;
    }
    if detail.state != PullRequestState::Merged {
        detail.state = checks.state;
    }
    detail.checks = checks.checks;
}

pub fn row_handoff(detail: &PullRequestDetail, conflicts: bool, in_thread: bool) -> Handoff {
    let context = PullRequestContextMetadata {
        number: detail.number,
        title: detail.title.0.clone(),
        url: detail.url.0.clone(),
        head_branch: detail.head_branch.0.clone(),
        base_branch: detail.base_branch.0.clone(),
        state: match detail.state {
            PullRequestState::Open => PullRequestContextMetadataState::Open,
            PullRequestState::Closed => PullRequestContextMetadataState::Closed,
            PullRequestState::Merged => PullRequestContextMetadataState::Merged,
        },
        is_draft: detail.is_draft,
    };
    let provider = &detail.provider.0;
    if conflicts {
        return Handoff {
            prompt: handoff::resolve_conflicts(&context, in_thread, provider),
            review_comments: Vec::new(),
        };
    }
    handoff::fix_findings(
        &context,
        Findings {
            threads: &[],
            comments: &[],
            checks: &detail.checks,
            comments_truncated: false,
        },
        in_thread,
        &HandoffText {
            provider,
            host_label: provider,
            readable_body: &|_| None,
        },
    )
}

fn append_to_draft(doc: &mut Value, id: &str, task: &Handoff) -> Result<(), ClientError> {
    let draft = &doc["draftsByThreadKey"][id];
    let reviews = draft
        .get("reviewComments")
        .filter(|value| value.is_array())
        .map(|value| serde_json::from_value(value.clone()))
        .transpose()?
        .unwrap_or_default();
    let next = handoff::append_handoff(
        &Handoff {
            prompt: draft["prompt"].as_str().unwrap_or("").to_owned(),
            review_comments: reviews,
        },
        task,
    );
    web_models::set_prompt(doc, id, &next.prompt);
    doc["draftsByThreadKey"][id]["reviewComments"] = serde_json::to_value(next.review_comments)?;
    Ok(())
}

pub fn insert_handoff<P: Platform + 'static>(
    drafts: &ComposerDraftService<P>,
    thread: &ThreadKey,
    task: &Handoff,
) -> Result<(), ClientError> {
    let id = drafts.thread_draft_key(thread);
    drafts.update(|doc| append_to_draft(doc, &id, task))?;
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum ThreadPrWriteError {
    #[error("Connection or selection changed. Review and try again.")]
    SessionChanged,
    #[error("Connection lost. The change may not have applied.")]
    DeliveryUnknown,
    #[error("Checked out, but the thread stayed where it was")]
    CheckoutWithoutDraft,
    #[error(transparent)]
    Failed(#[from] ClientError),
}

impl From<RpcCallError> for ThreadPrWriteError {
    fn from(error: RpcCallError) -> Self {
        match error {
            RpcCallError::NotSent(_) => Self::SessionChanged,
            RpcCallError::Unknown
            | RpcCallError::Defect
            | RpcCallError::Interrupted
            | RpcCallError::InvalidResponse
            | RpcCallError::Overflow => Self::DeliveryUnknown,
            RpcCallError::Rejected(errors) => {
                let mut rejected = crate::rpc::rejection(&errors);
                if let ClientError::Rejected {
                    detail: Some(detail),
                    ..
                } = &mut rejected
                    && let Some(cause) = errors.first()
                    && cause["_tag"] == "GitCommandError"
                    && let Some(reason) = cause["reason"].as_str()
                {
                    *detail = format!("{detail} ({reason})");
                }
                Self::Failed(rejected)
            }
        }
    }
}

async fn prepare_on_session(
    endpoint: &SessionEndpoint,
    input: GitPreparePullRequestThreadInput,
) -> Result<GitPreparePullRequestThreadResult, ThreadPrWriteError> {
    endpoint
        .command::<WsGitPreparePullRequestThreadRpc>(input)
        .await
        .map_err(Into::into)
}

type Write<T> = LocalBoxFuture<'static, Result<T, ThreadPrWriteError>>;

pub struct PreparedThread {
    pub draft_id: String,
    pub checkout: GitPreparePullRequestThreadResult,
}

pub struct CheckoutRequest {
    pub project: ProjectKey,
    pub cwd: TrimmedNonEmptyString,
    pub reference: String,
    pub mode: GitPreparePullRequestThreadMode,
    pub task: Option<Handoff>,
}

impl<P: Platform + Clone + 'static> ClientRuntime<P> {
    /// Poll a submitted PR write under the client runtime, including after its view leaves.
    /// The completion runs once with the original command's result.
    pub fn finish_thread_pr_write<T: 'static>(
        &self,
        write: Write<T>,
        finish: impl FnOnce(Result<T, ThreadPrWriteError>) + 'static,
    ) {
        self.spawn(async move { finish(write.await) }.boxed_local());
    }

    pub async fn thread_pr_checks(
        &self,
        environment: &EnvironmentId,
        reference: PullRequestRef,
    ) -> Result<Option<PullRequestChecks>, RpcCallError> {
        let endpoint = self
            .client(environment)
            .and_then(|client| client.session())
            .ok_or(RpcCallError::Interrupted)?;
        endpoint.command::<WsPullRequestsChecksRpc>(reference).await
    }

    pub fn thread_pr_can_write(&self, environment: &EnvironmentId, worktree: bool) -> bool {
        self.client(environment)
            .and_then(|client| client.session())
            .is_some_and(|session| {
                session.grants_scope(AuthEnvironmentScope::SourceControlWrite) == Some(true)
                    && (!worktree
                        || session.grants_scope(AuthEnvironmentScope::OrchestrationOperate)
                            == Some(true))
            })
    }

    pub fn thread_pr_action(
        &self,
        environment: &EnvironmentId,
        reference: PullRequestRef,
        action: PullRequestAction,
        method: Option<PullRequestMergeMethod>,
    ) -> Write<Option<PullRequestSummary>> {
        let endpoint = self.client(environment).and_then(|client| client.session());
        async move {
            let endpoint = endpoint.ok_or(ThreadPrWriteError::SessionChanged)?;
            let input = PullRequestActionInput {
                project_id: reference.project_id,
                host: reference.host,
                expected_account_id: reference.expected_account_id,
                allow_stale: reference.allow_stale,
                repository: reference.repository,
                number: reference.number,
                action,
                merge_method: method.map(Some),
                update_method: None,
                stack_number: None,
                expected_stack_heads: None,
                reply_with_summary: Some(Some(PullRequestActionInputReplyWithSummary)),
            };
            endpoint
                .command::<WsPullRequestsRunActionRpc>(input)
                .await
                .map_err(Into::into)
        }
        .boxed_local()
    }

    pub fn checkout_pull_request_draft(
        &self,
        request: CheckoutRequest,
        selection_current: impl Fn() -> bool + 'static,
    ) -> Write<PreparedThread> {
        let endpoint = self
            .client(&request.project.environment)
            .and_then(|client| client.session());
        let client = self.clone();
        async move {
            let endpoint = endpoint.ok_or(ThreadPrWriteError::SessionChanged)?;
            let threads = client.new_threads();
            if !selection_current() {
                return Err(ThreadPrWriteError::SessionChanged);
            }
            let draft_id = threads.open_project(request.project.clone(), None, None).await?;
            if !selection_current() {
                return Err(ThreadPrWriteError::SessionChanged);
            }
            let key = threads.draft_key(&draft_id).ok_or(ThreadPrWriteError::SessionChanged)?;
            if key.environment != request.project.environment {
                return Err(ThreadPrWriteError::SessionChanged);
            }
            let thread_id = (request.mode == GitPreparePullRequestThreadMode::Worktree)
                .then_some(Some(key.thread.clone()));
            let checkout = prepare_on_session(&endpoint, GitPreparePullRequestThreadInput {
                cwd: request.cwd,
                reference: TrimmedNonEmptyString(request.reference),
                mode: request.mode,
                thread_id,
            }).await?;
            let drafts = client.composer_drafts();
            let now = crate::time::iso_from_epoch_ms(client.host_platform().now_epoch_ms());
            let changed = drafts.update(|doc| {
                let current = &doc["draftThreadsByThreadKey"][&draft_id];
                if current["environmentId"] != request.project.environment.0
                    || current["projectId"] != request.project.project.0
                    || current["threadId"] != key.thread.0
                    || !current["promotedTo"].is_null()
                {
                    return Err(ClientError::Cancelled);
                }
                web_sessions::update_context(doc, web_sessions::Target::Draft(&draft_id), None, &json!({
                    "branch": checkout.branch,
                    "worktreePath": checkout.worktree_path,
                    "envMode": if checkout.worktree_path.is_some() { "worktree" } else { "local" },
                    "checkoutPullRequest": { "url": checkout.pull_request.url, "branch": checkout.branch }
                }), &now);
                if let Some(task) = &request.task {
                    append_to_draft(doc, &draft_id, task)?;
                }
                Ok(())
            });
            changed.map_err(|_| ThreadPrWriteError::CheckoutWithoutDraft)?;
            Ok(PreparedThread { draft_id, checkout })
        }.boxed_local()
    }
}
#[cfg(test)]
mod thread_panel_parity {
    use super::*;

    fn thread_with(links: Value) -> OrchestrationV2ThreadShell {
        let mut row =
            crate::testing::environment::shell(&[("alpha", "Alpha")])["threads"][0].clone();
        row["pullRequests"] = links;
        serde_json::from_value(row).expect("thread shell")
    }

    fn link(number: u64, linked_at: &str, snapshot: Value) -> Value {
        json!({"host":"github.com","repository":"org/widget","number":number,
            "url":format!("https://github.com/org/widget/pull/{number}"),
            "source":"manual","linkedAt":linked_at,"snapshot":snapshot,"stack":null})
    }

    fn snap(state: &str, updated_at: &str) -> Value {
        json!({"state":state,"title":"T","headBranch":"h","baseBranch":"main","isDraft":false,
            "updatedAt":updated_at,"syncedAt":updated_at})
    }

    /// TS isOpen(): `snapshot === null || state === "open"`; two open links -> newest linkedAt.
    #[test]
    fn probe_current_row_treats_unobserved_as_open_like_ts() {
        let thread = thread_with(json!([
            link(
                1,
                "2026-01-01T00:00:00.000Z",
                snap("open", "2026-01-01T00:00:00.000Z")
            ),
            link(2, "2026-02-01T00:00:00.000Z", Value::Null),
        ]));
        let rows = thread_rows(&thread);
        assert_eq!(rows[0].reference.number, 2, "TS current link is #2");
    }

    /// TS with no open links: latest by snapshot.updatedAt ?? linkedAt.
    #[test]
    fn probe_current_row_without_open_links_uses_latest_update_like_ts() {
        let thread = thread_with(json!([
            link(
                1,
                "2026-01-01T00:00:00.000Z",
                snap("merged", "2026-03-01T00:00:00.000Z")
            ),
            link(
                2,
                "2026-02-01T00:00:00.000Z",
                snap("closed", "2026-02-01T00:00:00.000Z")
            ),
        ]));
        let rows = thread_rows(&thread);
        assert_eq!(
            rows[0].reference.number, 1,
            "TS current link is #1 (updated 2026-03-01)"
        );
    }

    #[test]
    fn choosing_the_current_row_keeps_the_existing_order_of_other_rows() {
        let thread = thread_with(json!([
            link(
                1,
                "2026-01-01T00:00:00.000Z",
                snap("merged", "2026-03-01T00:00:00.000Z")
            ),
            link(
                3,
                "2026-01-15T00:00:00.000Z",
                snap("closed", "2026-02-15T00:00:00.000Z")
            ),
            link(
                2,
                "2026-02-01T00:00:00.000Z",
                snap("closed", "2026-02-01T00:00:00.000Z")
            ),
        ]));
        let rows = thread_rows(&thread);
        assert_eq!(
            rows.iter()
                .map(|row| row.reference.number)
                .collect::<Vec<_>>(),
            [1, 2, 3]
        );
    }

    #[test]
    fn probe_r2_open_links_rank_by_linked_at_not_updated_at() {
        let thread = thread_with(json!([
            link(
                1,
                "2026-01-01T00:00:00.000Z",
                snap("open", "2026-06-01T00:00:00.000Z")
            ),
            link(
                2,
                "2026-02-01T00:00:00.000Z",
                snap("open", "2026-02-01T00:00:00.000Z")
            ),
        ]));
        let order: Vec<_> = thread_rows(&thread)
            .iter()
            .map(|r| r.reference.number)
            .collect();
        assert_eq!(order[0], 2);
    }

    #[test]
    fn dismissed_stack_layers_do_not_appear() {
        let mut dismissed = link(2, "2026-02-01T00:00:00.000Z", Value::Null);
        dismissed["source"] = json!("stack-dismissed");
        let rows = thread_rows(&thread_with(json!([
            link(1, "2026-01-01T00:00:00.000Z", Value::Null),
            dismissed
        ])));
        assert_eq!(
            rows.iter().map(|r| r.reference.number).collect::<Vec<_>>(),
            [1]
        );
    }

    fn detail_with_state(state: PullRequestState) -> PullRequestDetail {
        let mut detail: PullRequestDetail = serde_json::from_str(
            include_str!("../../../../../fixtures/samples/PullRequestDetail.jsonl")
                .lines()
                .next()
                .expect("sample"),
        )
        .expect("PR detail");
        detail.state = state;
        detail.observed_at = Some(Some(t3_contracts::wire::JsNumber::from_f64(20.0).unwrap()));
        detail
    }

    fn checks_at(timestamp: f64) -> PullRequestChecks {
        serde_json::from_value(json!({
            "observedAt": timestamp, "state":"open",
            "checks":[{"name":"CI","status":"success","url":null,"description":null}]
        }))
        .expect("checks")
    }

    #[test]
    fn stale_checks_cannot_replace_detail_checks_or_state() {
        let mut detail = detail_with_state(PullRequestState::Closed);
        let expected = detail.clone();
        apply_check_result(&mut detail, checks_at(19.0));
        assert_eq!(detail, expected);
    }

    #[test]
    fn newer_checks_update_the_rollup_without_reopening_a_merged_pr() {
        let mut detail = detail_with_state(PullRequestState::Merged);
        let checks = checks_at(21.0);
        let expected = checks.checks.clone();
        apply_check_result(&mut detail, checks);
        assert_eq!(detail.state, PullRequestState::Merged);
        assert_eq!(detail.checks, expected);
    }

    #[test]
    fn sent_rpc_failures_have_uncertain_delivery() {
        for error in [
            RpcCallError::Interrupted,
            RpcCallError::Defect,
            RpcCallError::InvalidResponse,
            RpcCallError::Overflow,
            RpcCallError::Unknown,
        ] {
            assert_eq!(
                ThreadPrWriteError::from(error).to_string(),
                "Connection lost. The change may not have applied."
            );
        }
    }

    #[test]
    fn proactive_open_respects_preferences_placement_and_user_choice() {
        assert!(should_open_proactively(true, true, false, false, 4, 4));
        assert!(!should_open_proactively(false, true, false, false, 4, 4));
        assert!(!should_open_proactively(true, false, false, false, 4, 4));
        assert!(!should_open_proactively(true, true, true, false, 4, 4));
        assert!(!should_open_proactively(true, true, false, true, 4, 4));
        assert!(!should_open_proactively(true, true, false, false, 4, 5));
    }

    #[test]
    fn pull_request_click_keeps_user_and_browser_choices() {
        assert!(should_open_pull_request_in_app(true, false, true));
        assert!(!should_open_pull_request_in_app(false, false, true));
        assert!(!should_open_pull_request_in_app(true, true, true));
        assert!(!should_open_pull_request_in_app(true, false, false));
    }
}

#[cfg(test)]
mod checkout_tests {
    use super::*;
    use crate::{
        ClientStore,
        composition::Spawner,
        testing::{
            CallKind,
            environment::{EnvironmentPlatform, FakeEnvironment, shell},
        },
    };
    use futures::{FutureExt, executor::LocalPool, task::LocalSpawnExt};
    use std::rc::Rc;
    use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

    const PREPARE: &str = "git.preparePullRequestThread";
    const ACTION: &str = "pullRequests.runAction";

    fn input(mode: GitPreparePullRequestThreadMode) -> GitPreparePullRequestThreadInput {
        let thread_id = (mode == GitPreparePullRequestThreadMode::Worktree)
            .then(|| Some(crate::types::ThreadId("draft".into())));
        GitPreparePullRequestThreadInput {
            cwd: "/repo".into(),
            reference: "17".into(),
            mode,
            thread_id,
        }
    }

    fn setup(
        pool: &mut LocalPool,
    ) -> (
        FakeEnvironment,
        ClientRuntime<EnvironmentPlatform>,
        SessionEndpoint,
    ) {
        setup_with_permissions(
            pool,
            &[
                "orchestration:read",
                "source-control:write",
                "orchestration:operate",
            ],
        )
    }

    fn setup_with_permissions(
        pool: &mut LocalPool,
        permissions: &[&str],
    ) -> (
        FakeEnvironment,
        ClientRuntime<EnvironmentPlatform>,
        SessionEndpoint,
    ) {
        let spawner = pool.spawner();
        let spawn: Spawner = Rc::new(move |task| spawner.spawn_local(task).expect("spawn"));
        let fake = FakeEnvironment::at_origin("peer", "http://127.0.0.1:8777", spawn.clone());
        fake.set_permissions(permissions);
        fake.set_shell(shell(&[("alpha", "Alpha")]));
        fake.edit_config(|config| config["settings"]["defaultThreadEnvMode"] = json!("local"));
        fake.register(PREPARE, CallKind::Unary);
        fake.register(ACTION, CallKind::Unary);
        let client = ClientRuntime::new(
            fake.platform(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        let env = pool.run_until(client.pair(fake.pairing())).expect("pair");
        pool.run_until_stalled();
        let endpoint = client
            .client(&env)
            .and_then(|client| client.session())
            .expect("session");
        (fake, client, endpoint)
    }

    #[test]
    fn handler_defect_after_send_warns_once_for_checkout_ready_and_merge() {
        for action in [
            None,
            Some(PullRequestAction::Ready),
            Some(PullRequestAction::Merge),
        ] {
            let mut pool = LocalPool::new();
            let (fake, client, endpoint) = setup(&mut pool);
            let environment = endpoint.environment();
            let tag = if action.is_some() { ACTION } else { PREPARE };
            let deferred = fake.defer_reply(tag);
            let (send, receive) = futures::channel::oneshot::channel();
            pool.spawner()
                .spawn_local(async move {
                    let result = if let Some(action) = action {
                        let reference = request_reference(
                            crate::types::ProjectId("project".into()),
                            "github.com".into(),
                            "org/widget".into(),
                            17,
                        );
                        let method = (action == PullRequestAction::Merge)
                            .then_some(PullRequestMergeMethod::Merge);
                        client
                            .thread_pr_action(&environment, reference, action, method)
                            .await
                            .map(|_| ())
                    } else {
                        prepare_on_session(
                            &endpoint,
                            input(GitPreparePullRequestThreadMode::Worktree),
                        )
                        .await
                        .map(|_| ())
                    };
                    let _ = send.send(result);
                })
                .expect("submit");
            pool.run_until_stalled();
            assert_eq!(fake.calls(tag).len(), 1, "request reached the handler");
            drop(deferred);
            let error = pool
                .run_until(receive)
                .unwrap()
                .expect_err("handler stopped");
            assert_eq!(
                error.to_string(),
                "Connection lost. The change may not have applied."
            );
            pool.run_until_stalled();
            assert_eq!(fake.calls(tag).len(), 1, "must not replay the write");
        }
    }

    #[test]
    fn worktree_writes_also_require_orchestration_operate() {
        let mut pool = LocalPool::new();
        let (_, client, endpoint) =
            setup_with_permissions(&mut pool, &["orchestration:read", "source-control:write"]);
        let environment = endpoint.environment();
        assert!(client.thread_pr_can_write(&environment, false));
        assert!(!client.thread_pr_can_write(&environment, true));
    }

    #[test]
    fn confirmed_checkout_cannot_edit_a_promoted_or_retargeted_draft() {
        for (field, value) in [
            (
                "promotedTo",
                json!({"environmentId":"peer","threadId":"server"}),
            ),
            ("environmentId", json!("other")),
        ] {
            let mut pool = LocalPool::new();
            let (fake, client, _) = setup(&mut pool);
            let deferred = fake.defer_reply(PREPARE);
            let (send, receive) = futures::channel::oneshot::channel();
            let write = client.checkout_pull_request_draft(
                request(GitPreparePullRequestThreadMode::Worktree),
                || true,
            );
            pool.spawner()
                .spawn_local(async move {
                    let _ = send.send(write.await);
                })
                .unwrap();
            pool.run_until_stalled();
            assert_eq!(fake.calls(PREPARE).len(), 1);
            let drafts = client.composer_drafts();
            let id = drafts.document().borrow()["draftThreadsByThreadKey"]
                .as_object()
                .unwrap()
                .keys()
                .next()
                .unwrap()
                .to_owned();
            drafts
                .update(|doc| {
                    doc["draftThreadsByThreadKey"][&id][field] = value;
                    Ok(())
                })
                .unwrap();
            assert!(deferred.send(Ok(checkout_result(true))).is_ok());
            assert!(matches!(
                pool.run_until(receive).unwrap(),
                Err(ThreadPrWriteError::CheckoutWithoutDraft)
            ));
            assert!(drafts.view_key(&id).prompt.is_empty());
            assert_eq!(fake.calls(PREPARE).len(), 1);
        }
    }

    #[test]
    fn checkout_rejects_a_draft_retargeted_during_selection_validation() {
        let mut pool = LocalPool::new();
        let (fake, client, _) = setup(&mut pool);
        checkout_reply(&fake, true);
        let drafts = client.composer_drafts();
        let second_check = std::cell::Cell::new(false);
        let write = client.checkout_pull_request_draft(
            request(GitPreparePullRequestThreadMode::Worktree),
            move || {
                if second_check.replace(true) {
                    drafts
                        .update(|doc| {
                            let sessions = doc["draftThreadsByThreadKey"]
                                .as_object_mut()
                                .expect("reserved draft");
                            sessions.values_mut().next().expect("draft")["environmentId"] =
                                json!("other");
                            Ok(())
                        })
                        .expect("retarget reserved draft");
                }
                true
            },
        );
        let result = pool.run_until(write);
        assert!(fake.calls(PREPARE).is_empty());
        assert!(matches!(result, Err(ThreadPrWriteError::SessionChanged)));
    }

    #[test]
    fn replaced_session_before_checkout_sends_nothing() {
        let mut pool = LocalPool::new();
        let (fake, _client, endpoint) = setup(&mut pool);
        endpoint.invalidate();
        let error = pool
            .run_until(prepare_on_session(
                &endpoint,
                input(GitPreparePullRequestThreadMode::Local),
            ))
            .expect_err("old session");
        assert!(matches!(error, ThreadPrWriteError::SessionChanged));
        assert_eq!(
            error.to_string(),
            "Connection or selection changed. Review and try again."
        );
        assert!(fake.calls(PREPARE).is_empty());
    }

    #[test]
    fn a_lost_checkout_reply_is_unknown_and_the_write_is_sent_once() {
        let mut pool = LocalPool::new();
        let (fake, client, endpoint) = setup(&mut pool);
        let environment = endpoint.environment();
        let deferred = fake.defer_reply(PREPARE);
        let (report, result) = futures::channel::oneshot::channel();
        pool.spawner()
            .spawn_local(
                async move {
                    let result = prepare_on_session(
                        &endpoint,
                        input(GitPreparePullRequestThreadMode::Worktree),
                    )
                    .await;
                    let _ = report.send(result);
                }
                .boxed_local(),
            )
            .expect("submit");
        pool.run_until_stalled();
        let calls = fake.calls(PREPARE);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["threadId"], "draft");
        assert_eq!(calls[0]["mode"], "worktree");
        fake.disconnect_sockets();
        let error = pool
            .run_until(result)
            .expect("outcome")
            .expect_err("lost reply");
        drop(deferred);
        assert!(
            matches!(error, ThreadPrWriteError::DeliveryUnknown),
            "{error}"
        );
        pool.run_until(client.reconnect(&environment))
            .expect("reconnect after lost reply");
        pool.run_until_stalled();
        assert_eq!(fake.calls(PREPARE).len(), 1);
    }

    fn request(mode: GitPreparePullRequestThreadMode) -> CheckoutRequest {
        CheckoutRequest {
            project: ProjectKey {
                environment: EnvironmentId("peer".into()),
                project: crate::types::ProjectId("project".into()),
            },
            cwd: "/workspace/project".into(),
            reference: "17".into(),
            mode,
            task: Some(Handoff {
                prompt: "Fix the failing check".into(),
                review_comments: Vec::new(),
            }),
        }
    }

    #[test]
    fn handoff_uses_the_thread_draft_even_while_the_editor_answers_a_question() {
        let mut pool = LocalPool::new();
        let drafts = ComposerDraftService::new(Rc::new(crate::testing::FakePlatform::default()));
        pool.run_until(drafts.load()).expect("load drafts");
        let key = ThreadKey {
            environment: EnvironmentId("local".into()),
            thread: crate::types::ThreadId("thread".into()),
        };
        drafts.set_prompt(&key, "Keep my note".into(), 12).unwrap();
        drafts.set_editor_target(&key, Some("answer".into()));
        drafts
            .set_prompt(&key, "Keep my answer".into(), 14)
            .unwrap();
        insert_handoff(
            &drafts,
            &key,
            &Handoff {
                prompt: "Fix the failing check".into(),
                review_comments: Vec::new(),
            },
        )
        .expect("insert PR task");
        assert_eq!(
            drafts
                .view_key(&drafts.thread_draft_key(&key))
                .prompt
                .as_ref(),
            "Keep my note\n\nFix the failing check",
        );
        assert_eq!(drafts.view_key("answer").prompt.as_ref(), "Keep my answer");
    }

    fn checkout_result(worktree: bool) -> Value {
        json!({
            "pullRequest": {
                "number":17, "title":"PR", "url":"https://github.com/org/widget/pull/17",
                "baseBranch":"main", "headBranch":"feature", "state":"open"
            },
            "branch":"feature",
            "worktreePath":worktree.then_some("/workspace/worktree"),
        })
    }

    fn checkout_reply(fake: &FakeEnvironment, worktree: bool) {
        fake.reply(PREPARE, Ok(checkout_result(worktree)));
    }

    #[test]
    fn prepared_checkout_is_written_to_the_reserved_composer_draft_for_both_modes() {
        for mode in [
            GitPreparePullRequestThreadMode::Local,
            GitPreparePullRequestThreadMode::Worktree,
        ] {
            let mut pool = LocalPool::new();
            let (fake, client, _) = setup(&mut pool);
            let worktree = mode == GitPreparePullRequestThreadMode::Worktree;
            checkout_reply(&fake, worktree);
            let applied = pool
                .run_until(client.checkout_pull_request_draft(request(mode), || true))
                .expect("apply checkout");
            assert_eq!(
                client
                    .composer_drafts()
                    .view_key(&applied.draft_id)
                    .prompt
                    .as_ref(),
                "Fix the failing check"
            );
            let document = client.composer_drafts().document();
            let view = document.borrow();
            let draft = &view["draftThreadsByThreadKey"][&applied.draft_id];
            assert_eq!(draft["branch"], "feature");
            assert_eq!(
                draft["envMode"],
                if worktree { "worktree" } else { "local" }
            );
            assert_eq!(
                draft["checkoutPullRequest"]["url"],
                "https://github.com/org/widget/pull/17"
            );
            let calls = fake.calls(PREPARE);
            assert_eq!(calls.len(), 1);
            if worktree {
                assert_eq!(calls[0]["threadId"], draft["threadId"]);
            } else {
                assert!(calls[0].get("threadId").is_none());
            }
        }
    }

    #[test]
    fn checkout_bound_at_submit_refuses_a_replacement_session() {
        let mut pool = LocalPool::new();
        let (fake, client, endpoint) = setup(&mut pool);
        let environment = endpoint.environment();
        checkout_reply(&fake, false);
        let request = client
            .checkout_pull_request_draft(request(GitPreparePullRequestThreadMode::Local), || true);
        endpoint.invalidate();
        pool.run_until(client.reconnect(&environment))
            .expect("reconnect");
        pool.run_until_stalled();
        let replacement = client
            .client(&environment)
            .and_then(|client| client.session())
            .expect("replacement session");
        assert!(
            replacement.available::<WsGitPreparePullRequestThreadRpc>(&input(
                GitPreparePullRequestThreadMode::Local
            ))
        );
        assert!(matches!(
            pool.run_until(request),
            Err(ThreadPrWriteError::SessionChanged)
        ));
        assert!(fake.calls(PREPARE).is_empty());
    }

    #[test]
    fn selection_changed_at_submit_or_while_reserving_the_draft_refuses_the_checkout() {
        for changes_after_reservation in [false, true] {
            let mut pool = LocalPool::new();
            let (fake, client, _) = setup(&mut pool);
            checkout_reply(&fake, true);
            let check_count = std::cell::Cell::new(0);
            let result = pool.run_until(client.checkout_pull_request_draft(
                request(GitPreparePullRequestThreadMode::Worktree),
                move || {
                    let check = check_count.get();
                    check_count.set(check + 1);
                    changes_after_reservation && check == 0
                },
            ));
            assert!(matches!(result, Err(ThreadPrWriteError::SessionChanged)));
            assert!(fake.calls(PREPARE).is_empty());
            if !changes_after_reservation {
                assert!(
                    client.composer_drafts().document().borrow()["draftThreadsByThreadKey"]
                        .as_object()
                        .is_none_or(serde_json::Map::is_empty)
                );
            }
        }
    }
}
