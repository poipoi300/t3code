//! The diff lane's binding: `screens::panel::diff::DiffPanelBackend` over the client's
//! `DiffPanelService`. Mount with `diff::diff_panel_runtime(&client)`.
use crate::runtime::Rt;
use crate::screens::panel::diff::{DiffPanelBackend, DiffPanelRuntime};
use futures::{future::LocalBoxFuture, stream::LocalBoxStream};
use std::rc::Rc;
use t3_client::{
    ClientError,
    composition::ClientRuntime,
    platform::Platform,
    types::ThreadKey,
    workspace::diff_panel::{
        BaseRefChoice, BaseRefTarget, BranchCommitsView, DiffPanelService, DiffPanelSnapshot,
        comments::Side,
    },
};
use t3_contracts::{
    base_schemas::RunId, orchestration_v2::OrchestrationV2GetTurnItemInput, settings::DiffLayout,
};

struct DiffBinding<P: Platform + Clone + 'static>(DiffPanelService<P>);

pub fn diff_panel_runtime<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
) -> DiffPanelRuntime {
    DiffPanelRuntime(Rc::new(DiffBinding(client.diff_panel())))
}

impl<P: Platform + Clone + 'static> DiffPanelBackend for DiffBinding<P> {
    fn watch(&self, key: ThreadKey) -> LocalBoxStream<'static, Rc<DiffPanelSnapshot>> {
        let Some(runtime) = nsh_core::prelude::use_context::<Rt>() else {
            return self.0.watch(key);
        };
        let backend = runtime.backend();
        let service = self.0.clone();
        self.0.watch_with_tool_detail(key, move |key, input| {
            backend
                .file_change_detail(key.clone(), input.clone())
                .unwrap_or_else(|| service.file_change_detail(key, input))
        })
    }
    fn watch_repository(&self, key: ThreadKey) -> LocalBoxStream<'static, bool> {
        self.0.watch_repository(key)
    }
    fn base_refs(
        &self,
        target: BaseRefTarget,
        query: String,
    ) -> LocalBoxFuture<'static, Result<Vec<BaseRefChoice>, ClientError>> {
        self.0.base_refs(target, query)
    }
    fn select_base_ref(
        &self,
        target: &BaseRefTarget,
        base: Option<&str>,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        self.0.select_comparison_base(target, base)
    }
    fn branch_commits(&self, key: &ThreadKey) -> LocalBoxStream<'static, BranchCommitsView> {
        self.0.branch_commits(key)
    }
    fn select_scope(
        &self,
        key: &ThreadKey,
        value: &str,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        self.0.select_scope(key, value)
    }
    fn select_tool_call(
        &self,
        key: &ThreadKey,
        input: OrchestrationV2GetTurnItemInput,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        self.0.select_tool_call(key, input)
    }
    fn select_turn(
        &self,
        key: &ThreadKey,
        run: RunId,
        file_path: &str,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        self.0.select_turn(key, run, Some(file_path))
    }
    fn set_layout(&self, layout: DiffLayout) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        self.0.set_layout(layout)
    }
    fn set_ignore_whitespace(&self, ignore: bool) {
        self.0.set_ignore_whitespace(ignore);
    }
    fn set_hide_test_files(&self, hide: bool) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        self.0.set_hide_test_files(hide)
    }
    fn set_file_tree_open(&self, open: bool) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        self.0.set_file_tree_open(open)
    }
    fn toggle_file(&self, snapshot: &DiffPanelSnapshot, file_key: &str) {
        self.0.toggle_file(snapshot, file_key);
    }
    fn unfold_file(&self, snapshot: &DiffPanelSnapshot, file_key: &str) {
        self.0.unfold_file(snapshot, file_key);
    }
    fn toggle_all_files(&self, snapshot: &DiffPanelSnapshot) {
        self.0.toggle_all_files(snapshot);
    }
    fn refresh(&self, key: &ThreadKey) {
        self.0.refresh(key);
    }
    fn draft_comment_label(
        &self,
        snapshot: &DiffPanelSnapshot,
        side: Side,
        lines: (usize, usize),
    ) -> Option<String> {
        self.0.draft_comment_label(snapshot, side, lines)
    }
    fn add_review_comment(
        &self,
        key: &ThreadKey,
        snapshot: &DiffPanelSnapshot,
        side: Side,
        lines: (usize, usize),
        text: &str,
    ) -> Result<(), ClientError> {
        self.0.add_review_comment(key, snapshot, side, lines, text)
    }
    fn remove_review_comment(&self, key: &ThreadKey, id: &str) -> Result<(), ClientError> {
        self.0.remove_review_comment(key, id)
    }
}
