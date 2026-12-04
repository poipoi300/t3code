//! The diff panel's composed service: DiffPanel.tsx's hooks (`useCheckpointDiff`,
//! `reviewEnvironment.diffPreview`, `useClientSettings`, `useHideTestFiles`, the file-tree
//! toggle) over the client's store, queries and settings, and diffPanelStore.ts's mutations.

use super::{
    files::{PatchFiles, RenderablePatch, renderable_patch},
    lazy::{FilePatches, FilePatchesView},
    logic::{
        DiffBodyView, DiffQuery, FileAccess, GitScope, PatchState, ResolvedSelection, ScopeAction,
        TurnSummary, ordered_turn_summaries, resolve_body, resolve_selection, scope_action,
    },
    tool_call::{ToolCallPreview, tool_call_preview},
};
use crate::{
    ClientError,
    composition::{ClientRuntime, QueryLease},
    connection::Phase,
    persistence::{Record, decode_record},
    platform::{Platform, StorageArea, StorageKey, StorageWrite},
    rpc::{RpcCallError, RpcEndpoint, SessionEndpoint},
    services::{resources::ResourcePolicy, sessions::SessionBoundAction},
    thread_views::composer::{send::Changes, web_context, web_drafts, web_models},
    types::{Generation, SyncStatus, ThreadKey},
    view_logic::{
        context_references::remove_reference,
        session::questions::question_attachment_draft_prefix,
        shell::diff_state::{DiffStore, STORAGE_KEY, Selection, refresh_tool_call_target},
    },
    workspace::{
        git_panel::{Checkout, GitPanelState},
        vcs::CheckoutKey,
    },
};
use futures::{
    FutureExt, StreamExt,
    future::LocalBoxFuture,
    lock::Mutex,
    stream::{LocalBoxStream, SelectAll},
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};
use t3_contracts::{
    base_schemas::{RunId, TrimmedNonEmptyString},
    checkpoint_diff::{
        OrchestrationGetFullThreadDiffInput, OrchestrationGetTurnDiffInput, ThreadTurnDiff,
    },
    git::{VcsListRefsInput, VcsListRefsInputRefKind, VcsRef},
    orchestration_v2::{
        OrchestrationV2GetTurnItemInput, OrchestrationV2TurnItem, TurnItemFileChange,
    },
    orchestration_v2_id_table::IdOrIndex,
    review::{
        ReviewBranchCommitsInput, ReviewBranchCommitsResult, ReviewDiffPreviewInput,
        ReviewDiffPreviewInputSourceKind, ReviewDiffPreviewResult, ReviewDiffPreviewSourceKind,
    },
    rpc::{
        WsOrchestrationV2GetFullThreadDiffRpc, WsOrchestrationV2GetTurnDiffRpc,
        WsOrchestrationV2GetTurnItemRpc, WsReviewGetBranchCommitsRpc, WsReviewGetDiffPreviewRpc,
        WsVcsListRefsRpc,
    },
    settings::{DiffLayout, TimestampFormat},
};

const FILE_TREE_KEY: &str = "t3code.diffFileTreeOpen";
const HIDE_TEST_FILES_KEY: &str = "t3code.diffHideTestFiles";

/// Session state beside the shared [`DiffStore`]: the two `useLocalStorage` toggles.
#[derive(Default)]
pub struct DiffPanelState {
    file_tree_open: Cell<bool>,
    hide_test_files: Cell<bool>,
    loaded: Cell<bool>,
    selection_storage: Mutex<()>,
    comment_sequence: Cell<u64>,
    changes: Changes,
    tool_reads: RefCell<BTreeMap<ThreadKey, ToolRead>>,
}

pub type FileChangeDetail =
    LocalBoxFuture<'static, Result<Option<TurnItemFileChange>, ClientError>>;
type ToolDetail = Rc<dyn Fn(ThreadKey, OrchestrationV2GetTurnItemInput) -> FileChangeDetail>;
type ToolAnswer = Result<Option<Rc<ToolCallPreview>>, Rc<ClientError>>;

struct ToolRead {
    selection: Selection,
    binding: Result<SessionBoundAction<ThreadKey>, Rc<ClientError>>,
    attempt: Option<ToolAttempt>,
}

struct ToolAttempt {
    revision: String,
    answer: Rc<RefCell<Option<ToolAnswer>>>,
}

impl ToolRead {
    fn can_retry(&self) -> bool {
        self.binding.is_err()
            || self.attempt.as_ref().is_some_and(|attempt| {
                matches!(&*attempt.answer.borrow(), Some(Err(error))
                    if !matches!(error.as_ref(), ClientError::DeliveryUnknown))
            })
    }
}

/// What the panel shows for one thread, recomputed when any input changes.
#[derive(Debug, Clone, PartialEq)]
pub struct DiffPanelSnapshot {
    pub thread_present: bool,
    pub turns: Rc<Vec<TurnSummary>>,
    pub resolved: ResolvedSelection,
    pub view: DiffBodyView,
    /// The patch the view draws: test files left out while they are hidden (a requested file
    /// stays), the source otherwise.
    pub shown_patch: Option<Rc<str>>,
    /// Keys of the shown files, in order, with their paths.
    pub shown_files: Rc<Vec<(String, String)>>,
    /// Keys of every file of the selection.
    pub file_keys: Rc<Vec<String>>,
    pub collapsed: Rc<BTreeSet<String>>,
    /// The shown files with the view's line layout, for review comments.
    pub shown: Option<Rc<ShownFiles>>,
    /// The section's saved review comments under their lines.
    pub annotations: Rc<Vec<super::comments::CommentAnnotation>>,
    /// The file tree's rows over the shown files (`diffFileTreeEntries`).
    pub tree: Rc<Vec<super::tree::DiffTreeNode>>,
    pub test_file_count: usize,
    pub layout: DiffLayout,
    pub word_wrap: bool,
    pub timestamp_format: TimestampFormat,
    pub ignore_whitespace: bool,
    pub hide_test_files: bool,
    pub file_tree_open: bool,
    /// The git diff can be refreshed (a git selection of a checkout).
    pub can_refresh: bool,
    pub refreshing: bool,
    /// `comparisonHeadRef` and `comparisonBaseRef`, shown for the branch scope.
    pub comparison: Option<(String, Option<String>)>,
    pub base_refs: Option<BaseRefTarget>,
    pub file_patches: Option<FilePatchesView>,
}

/// The shown files of the patch and where their lines are in the view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShownFiles {
    pub files: Rc<PatchFiles>,
    pub indices: Vec<usize>,
    pub map: super::comments::ExcerptMap,
}

impl ShownFiles {
    fn shown(&self) -> Vec<&super::files::PatchFile> {
        self.indices.iter().map(|&i| &self.files.files[i]).collect()
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct BranchCommitsView {
    pub commits: Option<Rc<ReviewBranchCommitsResult>>,
    pub error: Option<String>,
    pub access: Option<FileAccess>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseRefTarget {
    key: ThreadKey,
    session: Generation,
    checkout: String,
    cwd: String,
    head: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseRefChoice {
    pub local: Option<String>,
    pub remote: Option<String>,
}

fn base_ref_choices(
    local: Vec<VcsRef>,
    remote: Vec<VcsRef>,
    head: &str,
    query: &str,
) -> Vec<BaseRefChoice> {
    let mut remote: Vec<_> = remote.into_iter().map(Some).collect();
    let mut choices = Vec::new();
    for local in local
        .into_iter()
        .filter(|reference| reference.name.0 != head)
    {
        let name = local.name.0;
        let candidates = || {
            remote.iter().enumerate().filter_map(|(index, reference)| {
                let reference = reference.as_ref()?;
                let remote = reference.remote_name.as_ref().and_then(Option::as_ref);
                let branch = remote
                    .and_then(|remote| reference.name.0.strip_prefix(&format!("{}/", remote.0)))
                    .unwrap_or(&reference.name.0);
                (branch == name).then_some((index, remote.is_some_and(|name| name.0 == "origin")))
            })
        };
        let paired = candidates()
            .find(|(_, origin)| *origin)
            .or_else(|| candidates().next());
        choices.push(BaseRefChoice {
            local: Some(name),
            remote: paired
                .and_then(|(index, _)| remote[index].take())
                .map(|r| r.name.0),
        });
    }
    choices.extend(remote.into_iter().flatten().map(|reference| BaseRefChoice {
        local: None,
        remote: Some(reference.name.0),
    }));
    let query = query.trim().to_lowercase();
    choices.retain(|choice| {
        choice
            .local
            .iter()
            .chain(&choice.remote)
            .any(|name| name.to_lowercase().contains(&query))
    });
    choices
}

#[derive(Clone)]
pub struct DiffPanelService<P: Platform + Clone + 'static> {
    runtime: ClientRuntime<P>,
    platform: P,
    shared: Rc<GitPanelState>,
}

fn storage_key(record: &str) -> StorageKey {
    StorageKey::new("diff-panel-state", None, record)
}

fn trimmed(value: &str) -> TrimmedNonEmptyString {
    TrimmedNonEmptyString(value.trim().to_owned())
}

impl<P: Platform + Clone + 'static> DiffPanelService<P> {
    pub(crate) fn new(runtime: ClientRuntime<P>, platform: P, shared: Rc<GitPanelState>) -> Self {
        Self {
            runtime,
            platform,
            shared,
        }
    }

    fn state(&self) -> &DiffPanelState {
        self.shared.diff_panel()
    }

    fn store(&self) -> &RefCell<DiffStore> {
        self.shared.diff_store()
    }

    /// Restores the persisted selection and toggles once; entries made before it finished win.
    async fn load(&self) {
        if self.state().loaded.get() {
            return;
        }
        let _storage = self.state().selection_storage.lock().await;
        if self.state().loaded.get() {
            return;
        }
        if let Ok(Some(bytes)) = self
            .platform
            .get(StorageArea::Ordinary, storage_key(STORAGE_KEY))
            .await
            && let Ok(record) =
                decode_record::<serde_json::Value>(&bytes, &storage_key(STORAGE_KEY), 2)
            && let Ok(saved) = DiffStore::decode(&record.payload.to_string())
        {
            let mut store = self.store().borrow_mut();
            for (key, selection) in saved.by_thread {
                store.by_thread.entry(key).or_insert(selection);
            }
            for (key, base) in saved.branch_base {
                store.branch_base.entry(key).or_insert(base);
            }
        }
        for (record, cell) in [
            (FILE_TREE_KEY, &self.state().file_tree_open),
            (HIDE_TEST_FILES_KEY, &self.state().hide_test_files),
        ] {
            if let Ok(Some(bytes)) = self
                .platform
                .get(StorageArea::Ordinary, storage_key(record))
                .await
                && let Ok(value) = decode_record::<bool>(&bytes, &storage_key(record), 1)
            {
                cell.set(value.payload);
            }
        }
        self.state().loaded.set(true);
        self.changed();
    }

    fn changed(&self) {
        let store = self.store().borrow();
        self.state()
            .tool_reads
            .borrow_mut()
            .retain(|key, read| store.by_thread.get(key) == Some(&read.selection));
        drop(store);
        self.state().changes.notify();
        self.shared.diff_changed();
    }

    fn save_selection(&self) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let service = self.clone();
        self.runtime.owned(
            async move {
                service.load().await;
                let _storage = service.state().selection_storage.lock().await;
                let encoded = service.store().borrow().encode();
                let value: serde_json::Value = serde_json::from_str(&encoded?)?;
                let record = Record::new("diff-panel-state", None, STORAGE_KEY, 2, value);
                service
                    .platform
                    .write(
                        StorageArea::Ordinary,
                        vec![StorageWrite {
                            key: storage_key(STORAGE_KEY),
                            value: Some(serde_json::to_vec(&record)?),
                        }],
                    )
                    .await?;
                Ok(())
            }
            .boxed_local(),
            || Err(ClientError::Cancelled),
        )
    }

    fn save_toggle(
        &self,
        record: &'static str,
        value: bool,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let platform = self.platform.clone();
        async move {
            let bytes =
                serde_json::to_vec(&Record::new("diff-panel-state", None, record, 1, value))?;
            platform
                .write(
                    StorageArea::Ordinary,
                    vec![StorageWrite {
                        key: storage_key(record),
                        value: Some(bytes),
                    }],
                )
                .await?;
            Ok(())
        }
        .boxed_local()
    }

    /// The menu row `value` chosen in the scope menu (`selectScopeValue`).
    pub fn select_scope(
        &self,
        key: &ThreadKey,
        value: &str,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let turns = self.turns(key);
        let selection = self.selection(key);
        let resolved = resolve_selection(key, &selection, &turns, None);
        match scope_action(value, &resolved, &turns) {
            ScopeAction::Git { unstaged } => {
                self.store().borrow_mut().select_git(key.clone(), unstaged)
            }
            ScopeAction::Commit(sha) => self.store().borrow_mut().select_commit(key.clone(), sha),
            ScopeAction::Turn(run) => return self.select_turn(key, run, None),
            ScopeAction::Nothing => return async { Ok(()) }.boxed_local(),
        }
        self.changed();
        self.save_selection()
    }

    /// `selectTurn`, for a chat link that opens a turn's diff at a file.
    pub fn select_turn(
        &self,
        key: &ThreadKey,
        run: RunId,
        file_path: Option<&str>,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        self.store()
            .borrow_mut()
            .select_turn(key.clone(), run, file_path);
        self.changed();
        self.save_selection()
    }

    pub fn select_tool_call(
        &self,
        key: &ThreadKey,
        target: OrchestrationV2GetTurnItemInput,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let source = ThreadKey {
            environment: key.environment.clone(),
            thread: target.thread_id.clone(),
        };
        let selection = Selection::ToolCall {
            thread_id: target.thread_id,
            item_id: target.item_id.clone(),
            revision: target.revision.flatten().unwrap_or_default(),
        };
        self.store()
            .borrow_mut()
            .by_thread
            .insert(key.clone(), selection.clone());
        let mut reads = self.state().tool_reads.borrow_mut();
        let retain = reads.get_mut(key).filter(|read| {
            matches!(&read.selection, Selection::ToolCall { thread_id, item_id, .. }
                if thread_id == &source.thread && item_id == &target.item_id)
                && !read.can_retry()
        });
        if let Some(read) = retain {
            read.selection = selection;
        } else {
            reads.insert(
                key.clone(),
                ToolRead {
                    selection,
                    binding: self
                        .runtime
                        .bind_action(&key.environment, source)
                        .map_err(Rc::new),
                    attempt: None,
                },
            );
        }
        drop(reads);
        self.changed();
        self.save_selection()
    }

    fn tool_answer(
        &self,
        key: &ThreadKey,
        selected: &Selection,
        current: &Selection,
        detail: &ToolDetail,
    ) -> Option<ToolAnswer> {
        let Selection::ToolCall {
            thread_id,
            item_id,
            revision,
        } = current
        else {
            return None;
        };
        let source = ThreadKey {
            environment: key.environment.clone(),
            thread: thread_id.clone(),
        };
        let mut reads = self.state().tool_reads.borrow_mut();
        let read = match reads.entry(key.clone()) {
            std::collections::btree_map::Entry::Occupied(read) => read.into_mut(),
            std::collections::btree_map::Entry::Vacant(read) => {
                // A selection restored from storage waits for the first live session.
                let binding = self
                    .runtime
                    .bind_action(&key.environment, source.clone())
                    .ok()?;
                read.insert(ToolRead {
                    selection: selected.clone(),
                    binding: Ok(binding),
                    attempt: None,
                })
            }
        };
        if let Some(attempt) = &read.attempt
            && &attempt.revision == revision
        {
            return attempt.answer.borrow().clone();
        }
        let binding = read
            .binding
            .as_ref()
            .map_err(Rc::clone)
            .and_then(|binding| binding.check(&self.runtime, Some(&source)).map_err(Rc::new));
        let answer = Rc::new(RefCell::new(binding.err().map(Err)));
        read.attempt = Some(ToolAttempt {
            revision: revision.clone(),
            answer: answer.clone(),
        });
        drop(reads);
        if answer.borrow().is_some() {
            return answer.borrow().clone();
        }

        let future = detail(
            source,
            OrchestrationV2GetTurnItemInput {
                thread_id: thread_id.clone(),
                item_id: item_id.clone(),
                revision: Some(Some(revision.clone())),
            },
        );
        let service = self.clone();
        drop(
            self.runtime.owned(
                async move {
                    *answer.borrow_mut() = Some(
                        future
                            .await
                            .map(|item| item.as_ref().map(|item| Rc::new(tool_call_preview(item))))
                            .map_err(Rc::new),
                    );
                    service.changed();
                }
                .boxed_local(),
                || (),
            ),
        );
        None
    }

    /// `selectBranchBaseRef`: `None` is Automatic.
    pub fn select_base_ref(
        &self,
        key: &ThreadKey,
        base_ref: Option<&str>,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        self.store().borrow_mut().select_base(key.clone(), base_ref);
        self.changed();
        self.save_selection()
    }

    fn base_ref_endpoint(&self, target: &BaseRefTarget) -> Result<SessionEndpoint, ClientError> {
        let state = self.runtime.store().snapshot();
        if state
            .environments
            .get(&target.key.environment)
            .map(|env| env.session)
            != Some(target.session)
            || self.cwd(&target.key).and_then(|(_, cwd)| cwd).as_ref() != Some(&target.checkout)
            || !matches!(self.selection(&target.key), Selection::Branch { .. })
        {
            return Err(ClientError::Cancelled);
        }
        self.runtime
            .client(&target.key.environment)
            .and_then(|client| client.session())
            .filter(SessionEndpoint::is_active)
            .ok_or(ClientError::Disconnected)
    }

    pub fn select_comparison_base(
        &self,
        target: &BaseRefTarget,
        base: Option<&str>,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        match self.base_ref_endpoint(target) {
            Ok(_) => self.select_base_ref(&target.key, base),
            Err(error) => async { Err(error) }.boxed_local(),
        }
    }

    pub fn base_refs(
        &self,
        target: BaseRefTarget,
        query: String,
    ) -> LocalBoxFuture<'static, Result<Vec<BaseRefChoice>, ClientError>> {
        let service = self.clone();
        async move {
            let endpoint = service.base_ref_endpoint(&target)?;
            let query = query.trim();
            let input = |kind| VcsListRefsInput {
                cwd: trimmed(&target.cwd),
                query: (!query.is_empty()).then(|| Some(trimmed(query))),
                cursor: None,
                include_matching_remote_refs: Some(Some(true)),
                ref_kind: Some(Some(kind)),
                refresh: None,
                limit: Some(Some(100)),
            };
            let (local, remote) = futures::try_join!(
                endpoint.call::<WsVcsListRefsRpc>(input(VcsListRefsInputRefKind::Local)),
                endpoint.call::<WsVcsListRefsRpc>(input(VcsListRefsInputRefKind::Remote)),
            )?;
            if !endpoint.is_active() {
                return Err(ClientError::Disconnected);
            }
            service.base_ref_endpoint(&target)?;
            Ok(base_ref_choices(
                local.refs,
                remote.refs,
                &target.head,
                query,
            ))
        }
        .boxed_local()
    }

    /// The panel's whitespace toggle; it overrides the setting for the session.
    pub fn set_ignore_whitespace(&self, ignore: bool) {
        self.store().borrow_mut().ignore_whitespace = Some(ignore);
        self.changed();
    }

    pub fn set_layout(
        &self,
        layout: DiffLayout,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let preferences = self.runtime.composer_preferences();
        async move {
            preferences
                .update(|settings| settings.diff_layout = layout)
                .await
        }
        .boxed_local()
    }

    pub fn set_hide_test_files(
        &self,
        hide: bool,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        self.state().hide_test_files.set(hide);
        self.changed();
        self.save_toggle(HIDE_TEST_FILES_KEY, hide)
    }

    pub fn set_file_tree_open(
        &self,
        open: bool,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        self.state().file_tree_open.set(open);
        self.changed();
        self.save_toggle(FILE_TREE_KEY, open)
    }

    /// `updateCollapsedFileKeys` for the selection's scope.
    pub fn update_collapsed(
        &self,
        snapshot: &DiffPanelSnapshot,
        update: impl FnOnce(&BTreeSet<String>) -> BTreeSet<String>,
    ) {
        let defaults = self.default_collapsed(&snapshot.file_keys);
        let scope = snapshot.resolved.collapse_scope.clone();
        let current = self
            .store()
            .borrow()
            .collapsed
            .get(&scope)
            .cloned()
            .unwrap_or(defaults.clone());
        let next = update(&current);
        if next == current {
            return;
        }
        self.store()
            .borrow_mut()
            .update_collapsed(scope, &defaults, |_| next);
        self.changed();
    }

    /// One file's fold (`toggleDiffFileCollapsed`).
    pub fn toggle_file(&self, snapshot: &DiffPanelSnapshot, file_key: &str) {
        self.update_collapsed(snapshot, |current| {
            let mut next = current.clone();
            if !next.remove(file_key) {
                next.insert(file_key.to_owned());
            }
            next
        });
    }

    /// Unfolds without ever folding (`unfoldDiffFile`, a reveal).
    pub fn unfold_file(&self, snapshot: &DiffPanelSnapshot, file_key: &str) {
        self.update_collapsed(snapshot, |current| {
            let mut next = current.clone();
            next.remove(file_key);
            next
        });
    }

    /// Expand all or collapse all over the shown files (`toggleAllDiffFiles`).
    pub fn toggle_all_files(&self, snapshot: &DiffPanelSnapshot) {
        let keys: Vec<String> = snapshot
            .shown_files
            .iter()
            .map(|(key, _)| key.clone())
            .collect();
        self.update_collapsed(snapshot, |current| {
            super::logic::toggle_all_files(&keys, current)
        });
    }

    /// The refresh button: the git diff is read again.
    pub fn refresh(&self, key: &ThreadKey) {
        let selection = self.selection(key);
        let resolved = resolve_selection(key, &selection, &self.turns(key), None);
        if let Some(input) = self.git_input(key, &resolved) {
            let mutation = self.runtime.project_files().workspace_mutation(key);
            self.git_lease(key, input, mutation.as_deref())
                .resource()
                .invalidate();
        }
    }

    /// Read the recorded item once, on the session that owns the tool-call selection.
    pub fn file_change_detail(
        &self,
        key: ThreadKey,
        input: OrchestrationV2GetTurnItemInput,
    ) -> FileChangeDetail {
        let runtime = self.runtime.clone();
        let binding = runtime.bind_action(&key.environment, key.clone());
        async move {
            if input.thread_id != key.thread {
                return Err(ClientError::SessionChanged);
            }
            let binding = binding?;
            let endpoint = binding.endpoint(&runtime, Some(&key))?;
            let item_id = input.item_id.clone();
            let result = endpoint
                .command::<WsOrchestrationV2GetTurnItemRpc>(input)
                .await
                .map_err(|error| match error {
                    RpcCallError::NotSent(_) => ClientError::SessionChanged,
                    RpcCallError::Rejected(_) => error.into_client_error(),
                    _ => ClientError::DeliveryUnknown,
                })?;
            binding.check(&runtime, Some(&key))?;
            Ok(match result.item {
                Some(OrchestrationV2TurnItem::FileChange(item))
                    if item.id == IdOrIndex::Id(item_id)
                        && item.thread_id == IdOrIndex::Id(key.thread) =>
                {
                    Some(*item)
                }
                _ => None,
            })
        }
        .boxed_local()
    }

    /// The draft's range label, as built by AnnotatableCodeView's `beginComment`.
    pub fn draft_comment_label(
        &self,
        snapshot: &DiffPanelSnapshot,
        side: super::comments::Side,
        lines: (usize, usize),
    ) -> Option<String> {
        let shown = snapshot.shown.as_ref()?;
        let comment = super::comments::review_comment(
            "draft",
            &snapshot.resolved.section_id,
            &super::logic::section_title_text(&snapshot.resolved.section_title),
            &shown.shown(),
            &shown.files.source,
            &shown.map,
            side,
            lines,
            "",
        )?;
        Some(comment.range_label)
    }

    /// `submitEntry`: the comment joins the composer draft's review comments, its reference
    /// placed in the prompt (`addReviewComment`).
    pub fn add_review_comment(
        &self,
        key: &ThreadKey,
        snapshot: &DiffPanelSnapshot,
        side: super::comments::Side,
        lines: (usize, usize),
        text: &str,
    ) -> Result<(), ClientError> {
        let shown = snapshot.shown.as_ref().ok_or_else(|| {
            ClientError::InvalidPayload("The diff has no files to comment on.".into())
        })?;
        let sequence = self.state().comment_sequence.get() + 1;
        self.state().comment_sequence.set(sequence);
        let id = format!("file-comment-{}-{sequence}", self.platform.monotonic_ms());
        let comment = super::comments::review_comment(
            &id,
            &snapshot.resolved.section_id,
            &super::logic::section_title_text(&snapshot.resolved.section_title),
            &shown.shown(),
            &shown.files.source,
            &shown.map,
            side,
            lines,
            text,
        )
        .ok_or_else(|| ClientError::InvalidPayload("Those lines are not in one file.".into()))?;
        let drafts = self.runtime.composer_drafts();
        let draft_key = drafts.thread_draft_key(key);
        // The web places the reference in an open answer only when that answer editor takes
        // text; a choice-only, responding or disabled question leaves it in the thread draft.
        let editor_key = match self.runtime.pending_user_input(key).view() {
            Some(view) => {
                let takes_text = !view.disabled
                    && view
                        .questions
                        .get(view.question_index)
                        .is_some_and(|question| question.allow_custom_answer != Some(Some(false)));
                if takes_text {
                    view.question_draft_key.clone()
                } else {
                    draft_key.clone()
                }
            }
            None => drafts.editor_draft_key(key),
        };
        let value = serde_json::to_value(&comment)?;
        drafts.update(|document| {
            web_context::add_in(
                document,
                &draft_key,
                &editor_key,
                web_context::Kind::Review,
                &[value],
                &key.thread.0,
                Default::default(),
            );
            Ok(())
        })?;
        Ok(())
    }

    /// `removeReviewComment`.
    pub fn remove_review_comment(&self, key: &ThreadKey, id: &str) -> Result<(), ClientError> {
        let drafts = self.runtime.composer_drafts();
        let draft_key = drafts.thread_draft_key(key);
        let prefix = question_attachment_draft_prefix(key);
        let reference = web_drafts::kind_context_id("review-comment", id);
        drafts.update(|document| {
            if web_context::remove(document, &draft_key, web_context::Kind::Review, id) {
                let answers = document["draftsByThreadKey"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter(|(key, _)| key.starts_with(&prefix))
                    .filter_map(|(key, draft)| {
                        let prompt = draft["prompt"].as_str()?;
                        let updated = remove_reference(prompt, &reference);
                        (updated != prompt).then(|| (key.clone(), updated))
                    })
                    .collect::<Vec<_>>();
                for (key, prompt) in answers {
                    web_models::set_prompt(document, &key, &prompt);
                }
            }
            Ok(())
        })?;
        Ok(())
    }

    fn review_comments(
        &self,
        key: &ThreadKey,
    ) -> Vec<crate::view_logic::session::review::ReviewCommentContext> {
        let drafts = self.runtime.composer_drafts();
        let draft_key = drafts.thread_draft_key(key);
        let document = drafts.document();
        let document = document.borrow();
        document["draftsByThreadKey"][&draft_key]["reviewComments"]
            .as_array()
            .map(|comments| {
                comments
                    .iter()
                    .filter_map(|c| serde_json::from_value(c.clone()).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn default_collapsed(&self, keys: &[String]) -> BTreeSet<String> {
        if self
            .runtime
            .composer_preferences()
            .snapshot()
            .diff_files_collapsed
        {
            keys.iter().cloned().collect()
        } else {
            BTreeSet::new()
        }
    }

    pub fn selection(&self, key: &ThreadKey) -> Selection {
        self.store()
            .borrow()
            .by_thread
            .get(key)
            .cloned()
            .unwrap_or_default()
    }

    fn turns(&self, key: &ThreadKey) -> Vec<TurnSummary> {
        self.runtime
            .store()
            .shared_thread(key)
            .map(|thread| ordered_turn_summaries(thread.checkpoints.iter().map(|c| c.as_ref())))
            .unwrap_or_default()
    }

    fn reconcile_turn(
        &self,
        key: &ThreadKey,
        turns: &[TurnSummary],
        selection: &Selection,
    ) -> bool {
        let Selection::Turn { turn_id, .. } = selection else {
            return false;
        };
        if turns.is_empty() || turns.iter().any(|turn| &turn.run_id == turn_id) {
            return false;
        }
        let run_ids: Vec<_> = turns.iter().map(|turn| turn.run_id.clone()).collect();
        self.store().borrow_mut().reconcile_turn(key, &run_ids);
        self.changed();
        true
    }

    /// The thread's checkout: its worktree, else its project's root.
    fn cwd(&self, key: &ThreadKey) -> Option<(bool, Option<String>)> {
        let shell = self.runtime.store().shared_shell(&key.environment)?;
        let thread = shell.threads.iter().find(|t| t.id.0 == key.thread.0)?;
        let cwd = thread
            .worktree_path
            .as_ref()
            .map(|p| p.0.clone())
            .or_else(|| {
                shell
                    .projects
                    .iter()
                    .find(|p| p.id == thread.project_id)
                    .map(|p| p.workspace_root.0.clone())
            });
        Some((true, cwd))
    }

    fn ignore_whitespace(&self) -> bool {
        self.store().borrow().ignore_whitespace.unwrap_or_else(|| {
            self.runtime
                .composer_preferences()
                .snapshot()
                .diff_ignore_whitespace
        })
    }

    fn git_input(
        &self,
        key: &ThreadKey,
        resolved: &ResolvedSelection,
    ) -> Option<ReviewDiffPreviewInput> {
        let DiffQuery::Git {
            scope,
            base_ref,
            commit,
        } = &resolved.query
        else {
            return None;
        };
        let cwd = self.cwd(key)?.1?;
        Some(ReviewDiffPreviewInput {
            cwd: trimmed(&cwd),
            base_ref: base_ref.as_deref().map(|b| Some(trimmed(b))),
            commit_sha: commit.as_deref().map(|c| Some(trimmed(c))),
            ignore_whitespace: Some(self.ignore_whitespace()),
            source_kind: commit.is_none().then_some(match scope {
                GitScope::Unstaged => ReviewDiffPreviewInputSourceKind::WorkingTree,
                _ => ReviewDiffPreviewInputSourceKind::BranchRange,
            }),
            tracked_only: None,
            metadata_only: None,
            file: None,
        })
    }

    fn git_lease(
        &self,
        key: &ThreadKey,
        input: ReviewDiffPreviewInput,
        mutation: Option<&str>,
    ) -> QueryLease<ReviewDiffPreviewResult> {
        self.runtime.query_scoped::<WsReviewGetDiffPreviewRpc>(
            &key.environment,
            input,
            ResourcePolicy::default(),
            mutation,
        )
    }

    /// `useFilesystemReadAccess` for the git preview: the connected session's grant for it.
    fn file_access(&self, key: &ThreadKey, input: Option<&ReviewDiffPreviewInput>) -> FileAccess {
        if let Some(session) = self
            .runtime
            .client(&key.environment)
            .and_then(|c| c.session())
        {
            let allowed =
                input.is_none_or(|input| session.available::<WsReviewGetDiffPreviewRpc>(input));
            return FileAccess {
                allowed,
                pending: false,
                error: None,
            };
        }
        let snapshot = self.runtime.store().snapshot();
        let connection = snapshot
            .environments
            .get(&key.environment)
            .and_then(|e| e.connection.clone());
        let pending = connection.as_ref().is_none_or(|c| {
            matches!(
                c.phase,
                Phase::Connected | Phase::Connecting | Phase::Backoff
            )
        });
        FileAccess {
            allowed: false,
            pending,
            error: (!pending).then(|| {
                connection
                    .and_then(|c| c.last_failure.as_ref().map(|f| f.detail.clone()))
                    .unwrap_or_else(|| "This environment is not connected.".into())
            }),
        }
    }

    /// The launcher shares the checkout's live Git status without mounting a diff query.
    pub fn watch_repository(&self, key: ThreadKey) -> LocalBoxStream<'static, bool> {
        let status = self.watch_repository_status(key);
        futures::stream::unfold((status, None), |(mut status, last)| async move {
            while let Some(value) = status.next().await {
                let available = value.unwrap_or(true);
                if last != Some(available) {
                    return Some((available, (status, Some(available))));
                }
            }
            None
        })
        .boxed_local()
    }

    /// Observe the checkout without assuming that it is a repository before Git responds.
    pub fn watch_repository_status(&self, key: ThreadKey) -> LocalBoxStream<'static, Option<bool>> {
        let service = self.clone();
        let environment = self.runtime.store().subscribe_environment(&key.environment);
        futures::stream::unfold((key, environment, None::<WatchedCheckout>, None), move |(key, mut environment, mut checkout, mut last)| {
            let service = service.clone();
            async move {
                loop {
                    futures::select! {
                        change = environment.next().fuse() => { change?; },
                        _ = observe_change(checkout.as_mut().map(|checkout| &mut checkout.changes)).fuse() => (),
                    }
                    let cwd = service.cwd(&key).and_then(|(_, cwd)| cwd);
                    service.observe_checkout(&key, &mut checkout, cwd.as_deref());
                    let session = service.session_generation(&key);
                    let available = checkout.as_ref().and_then(|c| c.lease.status.snapshot_for_session(session).value)
                        .map(|status| status.is_repo);
                    if last != Some(available) {
                        last = Some(available);
                        return Some((available, (key, environment, checkout, last)));
                    }
                }
            }
        }).boxed_local()
    }

    fn session_generation(&self, key: &ThreadKey) -> Option<Generation> {
        self.runtime
            .store()
            .snapshot()
            .environments
            .get(&key.environment)
            .map(|env| env.session)
    }

    fn observe_checkout(
        &self,
        key: &ThreadKey,
        checkout: &mut Option<WatchedCheckout>,
        cwd: Option<&str>,
    ) {
        if checkout
            .as_ref()
            .map(|checkout| checkout.target.cwd.as_str())
            == cwd
        {
            return;
        }
        *checkout = cwd.map(|cwd| {
            let target = CheckoutKey {
                environment: key.environment.clone(),
                cwd: cwd.to_owned(),
            };
            let lease = self.runtime.git_panel().checkout(&target);
            let changes = lease
                .status
                .observe(self.platform.monotonic_ms())
                .boxed_local();
            WatchedCheckout {
                target,
                lease,
                changes,
            }
        });
    }

    /// The panel's state for `key`, recomputed whenever the thread, the selection, a setting or
    /// the selected query changes. The selected query runs while the stream is held.
    pub fn watch(&self, key: ThreadKey) -> LocalBoxStream<'static, Rc<DiffPanelSnapshot>> {
        let service = self.clone();
        self.watch_with_tool_detail(key, move |key, input| {
            service.file_change_detail(key, input)
        })
    }

    pub fn watch_with_tool_detail(
        &self,
        key: ThreadKey,
        detail: impl Fn(ThreadKey, OrchestrationV2GetTurnItemInput) -> FileChangeDetail + 'static,
    ) -> LocalBoxStream<'static, Rc<DiffPanelSnapshot>> {
        let service = self.clone();
        let mut triggers: SelectAll<LocalBoxStream<'static, ()>> = SelectAll::new();
        triggers.push(
            self.runtime
                .store()
                .subscribe_environment(&key.environment)
                .map(|_| ())
                .boxed_local(),
        );
        triggers.push(self.state().changes.subscribe());
        triggers.push(self.shared.diff_changes());
        triggers.push(self.runtime.composer_preferences().changes());
        triggers.push(self.runtime.composer_drafts().changes());
        let watch = Watch {
            service,
            key,
            tool_detail: Rc::new(detail),
            triggers,
            checkout: None,
            active: None,
            files: None,
            parsed: None,
            tool_whitespace: None,
            shown: None,
            tree: None,
            comments: None,
            last: None,
            started: false,
        };
        futures::stream::unfold(watch, |mut watch| async move {
            if !watch.started {
                watch.started = true;
                watch.service.load().await;
            }
            loop {
                let (triggers, active, checkout) = (&mut watch.triggers, &mut watch.active, &mut watch.checkout);
                futures::select! {
                    change = triggers.next() => { change?; },
                    _ = observe_change(active.as_mut().map(|active| &mut active.changes)).fuse() => (),
                    _ = observe_change(checkout.as_mut().map(|checkout| &mut checkout.changes)).fuse() => (),
                    _ = observe_files(&mut watch.files).fuse() => (),
                }
                let snapshot = Rc::new(watch.compute());
                if watch.last.as_ref() != Some(&snapshot) {
                    watch.last = Some(snapshot.clone());
                    return Some((snapshot, watch));
                }
            }
        })
        .boxed_local()
    }

    /// The Commits submenu's list, read while the stream is held (`reviewEnvironment.branchCommits`).
    pub fn branch_commits(&self, key: &ThreadKey) -> LocalBoxStream<'static, BranchCommitsView> {
        let Some((_, Some(cwd))) = self.cwd(key) else {
            return futures::stream::once(async { BranchCommitsView::default() }).boxed_local();
        };
        let base = self.store().borrow().base(key);
        let input = ReviewBranchCommitsInput {
            cwd: trimmed(&cwd),
            base_ref: base.as_deref().map(|b| Some(trimmed(b))),
        };
        let access = self.file_access(key, None);
        if !access.allowed {
            return futures::stream::once(async move {
                BranchCommitsView {
                    access: Some(access),
                    ..Default::default()
                }
            })
            .boxed_local();
        }
        let lease = self.runtime.query::<WsReviewGetBranchCommitsRpc>(
            &key.environment,
            input,
            ResourcePolicy::default(),
        );
        lease
            .resource()
            .observe(self.platform.monotonic_ms())
            .map(move |_| {
                let state = lease.resource().snapshot();
                BranchCommitsView {
                    commits: state.value,
                    error: state.error,
                    access: None,
                }
            })
            .boxed_local()
    }
}

enum ActiveQuery {
    Checkpoint(QueryLease<ThreadTurnDiff>),
    Git(QueryLease<ReviewDiffPreviewResult>),
}

struct Active {
    identity: String,
    ignore_whitespace: bool,
    workspace_mutation: Option<String>,
    query: ActiveQuery,
    changes: LocalBoxStream<'static, u64>,
    /// The answer's diff as shared text, kept while the answer is the same allocation (held
    /// here, so a later answer cannot take its address).
    text: Option<(TextSource, Rc<str>)>,
    last_patch: Option<PatchState>,
    last_git: Option<Rc<ReviewDiffPreviewResult>>,
}

struct WatchedCheckout {
    target: CheckoutKey,
    lease: Rc<Checkout>,
    changes: LocalBoxStream<'static, u64>,
}

async fn observe_change(changes: Option<&mut LocalBoxStream<'static, u64>>) {
    if let Some(changes) = changes
        && changes.next().await.is_some()
    {
        return;
    }
    futures::future::pending::<()>().await;
}

async fn observe_files(files: &mut Option<FilePatches>) {
    if let Some(files) = files {
        files.changed().await;
    } else {
        futures::future::pending::<()>().await;
    }
}

#[derive(Clone)]
enum TextSource {
    Checkpoint(Rc<ThreadTurnDiff>),
    Git(Rc<ReviewDiffPreviewResult>, usize),
}

impl TextSource {
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Checkpoint(a), Self::Checkpoint(b)) => Rc::ptr_eq(a, b),
            (Self::Git(a, i), Self::Git(b, j)) => Rc::ptr_eq(a, b) && i == j,
            _ => false,
        }
    }
}

/// The shown patch text for (files, test files hidden, requested path).
type ShownPatch = (Rc<PatchFiles>, bool, Option<String>, Rc<str>);

type CachedAnnotations = (
    Rc<ShownFiles>,
    u64,
    String,
    Rc<Vec<super::comments::CommentAnnotation>>,
);

struct Watch<P: Platform + Clone + 'static> {
    service: DiffPanelService<P>,
    key: ThreadKey,
    tool_detail: ToolDetail,
    triggers: SelectAll<LocalBoxStream<'static, ()>>,
    checkout: Option<WatchedCheckout>,
    active: Option<Active>,
    files: Option<FilePatches>,
    /// The parsed files of the last patch text, by its allocation.
    parsed: Option<(Rc<str>, Option<RenderablePatch>)>,
    /// The recorded tool patch and its whitespace-filtered equivalent.
    tool_whitespace: Option<(Rc<PatchFiles>, Rc<PatchFiles>)>,
    /// The shown patch for (files, hidden, requested path).
    shown: Option<ShownPatch>,
    /// The tree of the shown patch, by its allocation.
    tree: Option<(Rc<str>, Rc<Vec<super::tree::DiffTreeNode>>)>,
    /// The section's annotations by (shown files, draft revision, section).
    comments: Option<CachedAnnotations>,
    last: Option<Rc<DiffPanelSnapshot>>,
    started: bool,
}

impl<P: Platform + Clone + 'static> Watch<P> {
    fn activate(
        &mut self,
        identity: String,
        ignore_whitespace: bool,
        workspace_mutation: Option<&str>,
        query: impl FnOnce() -> ActiveQuery,
    ) {
        if self.active.as_ref().is_some_and(|a| {
            a.identity == identity
                && a.ignore_whitespace == ignore_whitespace
                && a.workspace_mutation.as_deref() == workspace_mutation
        }) {
            return;
        }
        let previous = self
            .active
            .take()
            .filter(|active| active.identity == identity);
        if previous.is_none() {
            self.files = None;
        }
        let (last_patch, last_git) =
            previous.map_or((None, None), |active| (active.last_patch, active.last_git));
        let query = query();
        let now = self.service.platform.monotonic_ms();
        let changes = match &query {
            ActiveQuery::Checkpoint(lease) => lease.resource().observe(now).boxed_local(),
            ActiveQuery::Git(lease) => lease.resource().observe(now).boxed_local(),
        };
        self.active = Some(Active {
            identity,
            ignore_whitespace,
            workspace_mutation: workspace_mutation.map(str::to_owned),
            query,
            changes,
            text: None,
            last_git,
            last_patch,
        });
    }

    fn shared_text(
        cache: &mut Option<(TextSource, Rc<str>)>,
        source: TextSource,
        text: &str,
    ) -> Rc<str> {
        match cache {
            Some((at, shared)) if at.same(&source) => shared.clone(),
            _ => {
                let shared: Rc<str> = Rc::from(text);
                *cache = Some((source, shared.clone()));
                shared
            }
        }
    }

    fn renderable(&mut self, patch: &Rc<str>, checkpoint: bool) -> Option<RenderablePatch> {
        if let Some((text, parsed)) = &self.parsed
            && Rc::ptr_eq(text, patch)
        {
            return parsed.clone();
        }
        let parsed =
            if checkpoint && let Some(prefix) = super::files::complete_checkpoint_patch(patch) {
                renderable_patch(&Rc::from(prefix))
            } else {
                renderable_patch(patch)
            };
        self.parsed = Some((patch.clone(), parsed.clone()));
        parsed
    }

    fn tool_patch(
        &mut self,
        preview: Option<&ToolCallPreview>,
        ignore_whitespace: bool,
    ) -> Option<RenderablePatch> {
        let Some(RenderablePatch::Files(files)) = preview.and_then(|p| p.patch.as_ref()) else {
            self.tool_whitespace = None;
            return preview.and_then(|p| p.patch.clone());
        };
        if !ignore_whitespace {
            return Some(RenderablePatch::Files(files.clone()));
        }
        let filtered = match &self.tool_whitespace {
            Some((source, filtered)) if Rc::ptr_eq(source, files) => filtered.clone(),
            _ => {
                let filtered = files.without_tool_whitespace();
                self.tool_whitespace = Some((files.clone(), filtered.clone()));
                filtered
            }
        };
        Some(RenderablePatch::Files(filtered))
    }

    fn compute(&mut self) -> DiffPanelSnapshot {
        let service = self.service.clone();
        let key = self.key.clone();
        let settings = service.runtime.composer_preferences().snapshot();
        let mut selection = service.selection(&key);
        let turns = service.turns(&key);
        let store = service.runtime.store().snapshot();
        let environment = store.environments.get(&key.environment);
        let thread = environment.and_then(|env| env.threads.get(&key.thread));
        let live = thread.filter(|thread| thread.status == SyncStatus::Live);
        // A missing run in a cached or bounded projection may still exist on the server.
        if live.is_some_and(|thread| !thread.history.partial())
            && service.reconcile_turn(&key, &turns, &selection)
        {
            selection = service.selection(&key);
            drop(service.save_selection());
        }
        let checkout = service.cwd(&key);
        let thread_present = checkout.is_some();
        let cwd = checkout.as_ref().and_then(|(_, cwd)| cwd.as_deref());
        service.observe_checkout(&key, &mut self.checkout, cwd);
        let session = environment.map(|env| env.session);
        let status = self
            .checkout
            .as_ref()
            .map(|checkout| checkout.lease.status.snapshot_for_session(session));
        let is_git_repo = status
            .as_ref()
            .and_then(|status| status.value.as_ref())
            .is_none_or(|status| status.is_repo);
        let ignore_whitespace = service.ignore_whitespace();
        let resolved = resolve_selection(&key, &selection, &turns, None);
        let git_input = service.git_input(&key, &resolved);
        let mut patch = PatchState::default();
        let mut commit_subject = None;
        let mut comparison_head = None;
        let mut source_base = None;
        let mut preview_cwd = None;
        let mut deferred = None;
        let access = service.file_access(&key, git_input.as_ref());
        let mut tool_preview = None;
        if resolved.is_tool_call() && thread_present {
            let current =
                if let Some(projection) = live.and_then(|thread| thread.projection.as_ref()) {
                    refresh_tool_call_target(selection.clone(), &projection.visible_turn_items)
                } else {
                    selection.clone()
                };
            match service.tool_answer(&key, &selection, &current, &self.tool_detail) {
                None => patch.pending = true,
                Some(Err(error)) => patch.error = Some(error.to_string()),
                Some(Ok(preview)) => {
                    patch.answered = true;
                    patch.truncated = preview.as_ref().is_some_and(|preview| preview.truncated);
                    tool_preview = preview;
                }
            }
        }
        match (&resolved.query, &git_input) {
            _ if !is_git_repo => self.active = None,
            (DiffQuery::Checkpoint { from, to }, _) if thread_present && let Some(live) = live => {
                let (from, to) = (*from, *to);
                // Ordinals can be reused after rewind. Scope the query to the live projection
                // and selected run so the first response cannot belong to the displaced turn.
                let scope = format!(
                    "{}:{}:{cwd:?}:{}",
                    live.session.0, live.generation, resolved.section_id
                );
                let identity = format!("checkpoint:{from}:{to}:{scope}");
                let runtime = service.runtime.clone();
                let thread = key.clone();
                self.activate(identity, ignore_whitespace, None, move || {
                    let ignore = Some(ignore_whitespace);
                    ActiveQuery::Checkpoint(if from == 0 {
                        runtime.query_scoped::<WsOrchestrationV2GetFullThreadDiffRpc>(
                            &thread.environment,
                            OrchestrationGetFullThreadDiffInput {
                                thread_id: thread.thread.clone(),
                                to_turn_count: to,
                                ignore_whitespace: ignore,
                            },
                            ResourcePolicy::default(),
                            Some(&scope),
                        )
                    } else {
                        runtime.query_scoped::<WsOrchestrationV2GetTurnDiffRpc>(
                            &thread.environment,
                            OrchestrationGetTurnDiffInput {
                                from_turn_count: from,
                                to_turn_count: to,
                                thread_id: thread.thread.clone(),
                                ignore_whitespace: ignore,
                            },
                            ResourcePolicy::default(),
                            Some(&scope),
                        )
                    })
                });
            }
            (DiffQuery::Git { .. }, Some(input)) if access.allowed => {
                let identity = format!("git:{session:?}:{cwd:?}:{:?}", resolved.query);
                let mutation = service.runtime.project_files().workspace_mutation(&key);
                self.activate(identity, ignore_whitespace, mutation.as_deref(), || {
                    ActiveQuery::Git(service.git_lease(&key, input.clone(), mutation.as_deref()))
                });
            }
            _ if resolved.turn_selected() && live.is_none() => {
                self.active = None;
                let connection = environment.and_then(|env| env.connection.as_deref());
                patch.error = thread.and_then(|thread| thread.error.clone()).or_else(|| {
                    let connection = connection?;
                    matches!(
                        connection.phase,
                        Phase::Blocked | Phase::Offline | Phase::Available
                    )
                    .then(|| {
                        connection.last_failure.as_ref().map_or_else(
                            || "This environment is not connected.".into(),
                            |failure| failure.detail.clone(),
                        )
                    })
                });
                patch.pending = patch.error.is_none();
            }
            _ => self.active = None,
        }
        if let Some(Active {
            query,
            text,
            last_patch,
            last_git,
            ..
        }) = self.active.as_mut()
        {
            match query {
                ActiveQuery::Checkpoint(lease) => {
                    let state = lease
                        .resource()
                        .snapshot_for_session(live.map(|thread| thread.session));
                    patch.pending =
                        state.loading || (state.value.is_none() && state.error.is_none());
                    patch.answered = state.value.is_some();
                    patch.error = state.error.clone();
                    if let Some(value) = &state.value {
                        patch.patch = Some(Self::shared_text(
                            text,
                            TextSource::Checkpoint(value.clone()),
                            &value.diff,
                        ));
                    }
                    if patch.answered {
                        *last_patch = patch
                            .patch
                            .as_ref()
                            .filter(|p| !p.is_empty())
                            .map(|_| patch.clone());
                    } else if let Some(previous) = last_patch {
                        patch = PatchState {
                            pending: patch.pending,
                            error: patch.error,
                            ..previous.clone()
                        };
                    }
                }
                ActiveQuery::Git(lease) => {
                    let state = lease.resource().snapshot_for_session(session);
                    patch.pending =
                        state.loading || (state.value.is_none() && state.error.is_none());
                    patch.error = state.error.clone();
                    if let Some(value) = state.value {
                        *last_git = Some(value);
                    }
                    patch.answered = last_git.is_some();
                    if let Some(value) = last_git.as_ref() {
                        preview_cwd = Some(value.cwd.0.clone());
                        let kind = match resolved.git_scope {
                            GitScope::Unstaged => ReviewDiffPreviewSourceKind::WorkingTree,
                            GitScope::Commit => ReviewDiffPreviewSourceKind::Commit,
                            GitScope::Branch => ReviewDiffPreviewSourceKind::BranchRange,
                        };
                        patch.incomplete = value.incomplete == Some(true);
                        if let Some((at, source)) = value
                            .sources
                            .iter()
                            .enumerate()
                            .find(|(_, s)| s.kind == kind)
                        {
                            patch.patch = Some(Self::shared_text(
                                text,
                                TextSource::Git(value.clone(), at),
                                &source.diff,
                            ));
                            patch.truncated = source.truncated;
                            patch.source_has_files =
                                source.files.as_ref().is_some_and(|f| !f.is_empty());
                            if patch.source_has_files
                                && (patch.truncated || source.patches_deferred == Some(true))
                            {
                                deferred = Some((value.clone(), at));
                                patch.truncated = false;
                            }
                            patch.source_stat = source.files.as_ref().map(|files| {
                                files.iter().fold(
                                    Default::default(),
                                    |total: super::files::DiffLineStat, file| {
                                        super::files::DiffLineStat {
                                            additions: total.additions + encoded(&file.additions),
                                            deletions: total.deletions + encoded(&file.deletions),
                                        }
                                    },
                                )
                            });
                            comparison_head = source.head_ref.as_ref().map(|r| r.0.clone());
                            source_base = source.base_ref.as_ref().map(|r| r.0.clone());
                            if resolved.commit_sha.is_some()
                                && source.head_ref.as_ref().map(|r| &r.0)
                                    == resolved.commit_sha.as_ref()
                            {
                                commit_subject =
                                    source.commit_subject.as_ref().map(|s| s.0.clone());
                            }
                        }
                    }
                }
            }
        }
        if let Some((preview, at)) = deferred {
            if !self
                .files
                .as_ref()
                .is_some_and(|files| Rc::ptr_eq(&files.preview, &preview))
                && let Some(input) = git_input.as_ref()
                && let Some(endpoint) = service
                    .runtime
                    .client(&key.environment)
                    .and_then(|client| client.session())
            {
                self.files = Some(FilePatches::new(
                    preview,
                    at,
                    input.clone(),
                    endpoint,
                    self.files.as_ref(),
                ));
            }
        } else {
            self.files = None;
        }
        let resolved = resolve_selection(&key, &selection, &turns, commit_subject.as_deref());
        if resolved.is_git()
            && access.allowed
            && patch.answered
            && !patch.pending
            && patch.error.is_none()
            && patch.patch.is_none()
            && let Some(error) = status.as_ref().and_then(|status| status.error.clone())
        {
            patch.error = Some(error);
        }
        if !resolved.is_tool_call() {
            self.tool_whitespace = None;
        }
        let renderable = if resolved.is_tool_call() {
            self.tool_patch(tool_preview.as_deref(), ignore_whitespace)
        } else if let Some(files) = &mut self.files {
            files.renderable()
        } else {
            patch
                .patch
                .as_ref()
                .and_then(|p| self.renderable(p, resolved.turn_selected()))
        };
        let mut view = resolve_body(
            thread_present,
            is_git_repo,
            &resolved,
            &turns,
            &access,
            &patch,
            renderable.as_ref(),
        );
        if let (Some(preview), super::logic::DiffBody::Files(files)) = (&tool_preview, &view.body)
            && let Some(omitted) = preview.recorded_file_count.checked_sub(files.files.len())
            && omitted > 0
        {
            view.banners.push(super::logic::Banner::OmittedToolFiles {
                recorded: preview.recorded_file_count,
                omitted,
            });
        }
        if matches!(view.body, super::logic::DiffBody::Empty { .. })
            && let Some(preview) =
                tool_preview.filter(|preview| preview.before.is_some() || preview.after.is_some())
        {
            view.body = super::logic::DiffBody::RecordedContent(preview);
        }
        let hide = service.state().hide_test_files.get();
        let mut shown_index = None;
        let (shown_patch, shown_files, file_keys, test_file_count, tree) = match &view.body {
            super::logic::DiffBody::Files(files) => {
                let keys = files.file_keys(resolved.is_git());
                let is_shown = |path: &str| {
                    !hide
                        || Some(path) == resolved.file_path.as_deref()
                        || !super::changed_file_kind::is_test_changed_file(path)
                };
                let test_count = files
                    .files
                    .iter()
                    .filter(|f| super::changed_file_kind::is_test_changed_file(f.path()))
                    .count();
                let shown_text = match &self.shown {
                    Some((source, h, path, text))
                        if Rc::ptr_eq(source, files)
                            && *h == hide
                            && path == &resolved.file_path =>
                    {
                        text.clone()
                    }
                    _ => {
                        let text = files.joined(|f| is_shown(f.path()));
                        self.shown = Some((
                            files.clone(),
                            hide,
                            resolved.file_path.clone(),
                            text.clone(),
                        ));
                        text
                    }
                };
                let shown: Vec<_> = files
                    .files
                    .iter()
                    .zip(&keys)
                    .filter(|(f, _)| is_shown(f.path()))
                    .map(|(f, key)| (key.clone(), f.path().to_owned()))
                    .collect();
                let tree = match &self.tree {
                    Some((text, tree)) if Rc::ptr_eq(text, &shown_text) => tree.clone(),
                    _ => {
                        let entries = super::tree::diff_file_tree_entries(
                            files.files.iter().filter(|f| is_shown(f.path())),
                        );
                        let tree = Rc::new(super::tree::diff_file_tree(&entries));
                        self.tree = Some((shown_text.clone(), tree.clone()));
                        tree
                    }
                };
                let indices: Vec<usize> = files
                    .files
                    .iter()
                    .enumerate()
                    .filter(|(_, f)| is_shown(f.path()))
                    .map(|(i, _)| i)
                    .collect();
                shown_index = Some(match &self.comments {
                    Some((index, ..))
                        if Rc::ptr_eq(&index.files, files) && index.indices == indices =>
                    {
                        index.clone()
                    }
                    _ => Rc::new(ShownFiles {
                        map: super::comments::ExcerptMap::new(
                            indices.iter().map(|&i| &files.files[i]),
                        ),
                        files: files.clone(),
                        indices,
                    }),
                });
                (
                    Some(shown_text),
                    Rc::new(shown),
                    Rc::new(keys),
                    test_count,
                    tree,
                )
            }
            _ => (None, Rc::default(), Rc::default(), 0, Rc::default()),
        };
        let annotations = match &shown_index {
            None => {
                self.comments = None;
                Rc::default()
            }
            Some(index) => {
                let drafts = service.runtime.composer_drafts();
                let revision = drafts.view_key(&drafts.thread_draft_key(&key)).revision;
                match &self.comments {
                    Some((cached, at, section, annotations))
                        if Rc::ptr_eq(cached, index)
                            && *at == revision
                            && section == &resolved.section_id =>
                    {
                        annotations.clone()
                    }
                    _ => {
                        let annotations = Rc::new(super::comments::comment_annotations(
                            &service.review_comments(&key),
                            &resolved.section_id,
                            &index.shown(),
                            &index.files.source,
                            &index.map,
                        ));
                        self.comments = Some((
                            index.clone(),
                            revision,
                            resolved.section_id.clone(),
                            annotations.clone(),
                        ));
                        annotations
                    }
                }
            }
        };
        let defaults = service.default_collapsed(&file_keys);
        let collapsed = service
            .store()
            .borrow()
            .collapsed
            .get(&resolved.collapse_scope)
            .cloned()
            .unwrap_or(defaults);
        let can_refresh = is_git_repo && resolved.is_git() && git_input.is_some();
        let comparison = (resolved.git_scope == GitScope::Branch && can_refresh && access.allowed)
            .then(|| {
                (
                    comparison_head
                        .or_else(|| {
                            status.and_then(|status| status.value).and_then(|status| {
                                status.ref_name.as_ref().map(|name| name.0.clone())
                            })
                        })
                        .unwrap_or_else(|| "HEAD".into()),
                    source_base.or_else(|| resolved.base_ref.clone()),
                )
            });
        let base_refs = comparison.as_ref().and_then(|(head, _)| {
            Some(BaseRefTarget {
                key: key.clone(),
                checkout: cwd?.to_owned(),
                cwd: preview_cwd.unwrap_or_else(|| cwd.unwrap_or_default().to_owned()),
                head: head.clone(),
                session: session?,
            })
        });
        let refreshing = can_refresh && patch.pending;
        DiffPanelSnapshot {
            thread_present,
            turns: Rc::new(turns),
            view,
            shown_patch,
            shown_files,
            file_keys,
            collapsed: Rc::new(collapsed),
            shown: shown_index,
            annotations,
            tree,
            test_file_count,
            layout: settings.diff_layout.clone(),
            word_wrap: settings.word_wrap,
            timestamp_format: settings.timestamp_format.clone(),
            ignore_whitespace,
            hide_test_files: hide,
            file_tree_open: service.state().file_tree_open.get(),
            can_refresh,
            refreshing,
            comparison,
            base_refs,
            file_patches: self.files.as_ref().map(FilePatches::view),
            resolved,
        }
    }
}

pub(super) fn encoded(value: &t3_contracts::vcs::EncodedNumber) -> u64 {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_f64())
        .filter(|n| n.is_finite() && *n >= 0.0)
        .map_or(0, |n| n as u64)
}
