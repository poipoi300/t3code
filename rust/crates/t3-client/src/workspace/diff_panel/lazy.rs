//! The repository preview's file list and the patches requested at the viewport boundary.

use super::{files, service::encoded};
use crate::{
    ClientError,
    rpc::{RpcEndpoint, SessionEndpoint},
    workspace::project_files::tree::compare_names,
};
use futures::{
    FutureExt, StreamExt, channel::mpsc, future::LocalBoxFuture, stream::FuturesUnordered,
};
use std::{
    collections::{BTreeMap, VecDeque},
    fmt::{self, Write},
    rc::Rc,
};
use t3_contracts::{
    review::{
        ReviewDiffFileStat, ReviewDiffPreviewInput, ReviewDiffPreviewInputFile,
        ReviewDiffPreviewInputFileSourceKind, ReviewDiffPreviewResult, ReviewDiffPreviewSourceKind,
    },
    rpc::WsReviewGetDiffPreviewRpc,
};

const BATCH_SIZE: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilePatchStatus {
    Waiting,
    Loading,
    Ready,
    Truncated,
    Failed,
}

#[derive(Clone)]
pub struct FilePatchesView {
    states: Rc<BTreeMap<String, FilePatchStatus>>,
    initial_loading: bool,
    endpoint: SessionEndpoint,
    demand: Rc<mpsc::UnboundedSender<Request>>,
}

impl fmt::Debug for FilePatchesView {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FilePatchesView")
            .field("states", &self.states)
            .field("initial_loading", &self.initial_loading)
            .finish_non_exhaustive()
    }
}

impl PartialEq for FilePatchesView {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.demand, &other.demand)
            && self.states == other.states
            && self.initial_loading == other.initial_loading
    }
}

impl FilePatchesView {
    pub fn status(&self, path: &str) -> Option<FilePatchStatus> {
        self.states.get(path).copied()
    }

    /// Wait for the first batch to lay out the code before using the viewport.
    pub fn waiting_near_viewport(&self, path: &str) -> bool {
        !self.initial_loading && self.status(path) == Some(FilePatchStatus::Waiting)
    }

    pub fn is_loading(&self) -> bool {
        self.states
            .values()
            .any(|status| *status == FilePatchStatus::Loading)
    }

    /// A pending header is near the viewport. Load a batch starting there.
    pub fn load_next(&self, at: &str) -> bool {
        self.send(Request::Near(at.to_owned()))
    }

    /// A tree reveal asks for this file even when it is outside the next batch.
    pub fn request(&self, path: &str) -> bool {
        self.send(Request::Load(path.to_owned()))
    }

    pub fn retry(&self, path: &str) -> bool {
        self.send(Request::Retry(path.to_owned()))
    }

    fn send(&self, request: Request) -> bool {
        self.endpoint.is_active() && self.demand.unbounded_send(request).is_ok()
    }
}

#[derive(Debug)]
enum Request {
    Near(String),
    Load(String),
    Retry(String),
}

struct File {
    stat: ReviewDiffFileStat,
    status: FilePatchStatus,
    patch: Option<Rc<str>>,
}

type Answer = (String, Result<(Rc<str>, bool), ClientError>);

pub(super) struct FilePatches {
    pub preview: Rc<ReviewDiffPreviewResult>,
    pub source_index: usize,
    endpoint: SessionEndpoint,
    input: ReviewDiffPreviewInput,
    files: BTreeMap<String, File>,
    order: Vec<String>,
    queued: VecDeque<String>,
    reads: FuturesUnordered<LocalBoxFuture<'static, Answer>>,
    demand: Rc<mpsc::UnboundedSender<Request>>,
    requests: mpsc::UnboundedReceiver<Request>,
    rendered: Option<files::RenderablePatch>,
}

impl FilePatches {
    pub fn new(
        preview: Rc<ReviewDiffPreviewResult>,
        source_index: usize,
        mut input: ReviewDiffPreviewInput,
        endpoint: SessionEndpoint,
        previous: Option<&Self>,
    ) -> Self {
        let source = &preview.sources[source_index];
        input.cwd = preview.cwd.clone();
        input.base_ref = if source.kind == ReviewDiffPreviewSourceKind::Commit {
            input.base_ref
        } else {
            source.base_ref.clone().map(Some).or(input.base_ref)
        };
        if source.kind == ReviewDiffPreviewSourceKind::Commit {
            input.commit_sha = Some(Some(source.id.clone()));
        }
        input.source_kind = None;
        input.metadata_only = None;
        let previous = previous.filter(|old| {
            let previous = &old.preview.sources[old.source_index];
            old.preview.cwd == preview.cwd
                && previous.kind == source.kind
                && previous.base_ref == source.base_ref
                && previous.head_ref == source.head_ref
                && old.input.ignore_whitespace == input.ignore_whitespace
        });
        let files: BTreeMap<_, _> = source
            .files
            .iter()
            .flatten()
            .map(|stat| {
                let path = stat.path.clone();
                let file = previous.and_then(|old| old.files.get(&path));
                (
                    path,
                    File {
                        stat: stat.clone(),
                        status: FilePatchStatus::Waiting,
                        patch: file.and_then(|file| file.patch.clone()),
                    },
                )
            })
            .collect();
        let mut order: Vec<_> = files.keys().cloned().collect();
        order.sort_by(|left, right| compare_names(left, right));
        let (demand, requests) = mpsc::unbounded();
        let mut this = Self {
            preview,
            source_index,
            endpoint,
            input,
            files,
            order,
            queued: VecDeque::new(),
            reads: FuturesUnordered::new(),
            demand: Rc::new(demand),
            requests,
            rendered: None,
        };
        for index in 0..this.order.len() {
            let path = &this.order[index];
            if index < BATCH_SIZE
                || previous.is_some_and(|old| {
                    old.files
                        .get(path)
                        .is_some_and(|file| file.status != FilePatchStatus::Waiting)
                })
            {
                this.queue(path.clone());
            }
        }
        this.start_reads();
        this
    }

    fn queue(&mut self, path: String) {
        if let Some(file) = self.files.get_mut(&path)
            && !matches!(
                file.status,
                FilePatchStatus::Loading | FilePatchStatus::Ready
            )
        {
            file.status = FilePatchStatus::Loading;
            self.queued.push_back(path);
        }
    }

    fn handle_request(&mut self, request: Request) {
        let (path, required) = match request {
            Request::Near(path) => {
                if self
                    .files
                    .get(&path)
                    .is_some_and(|file| file.status == FilePatchStatus::Waiting)
                    && let Ok(first) = self
                        .order
                        .binary_search_by(|candidate| compare_names(candidate, &path))
                {
                    for index in first..(first + BATCH_SIZE).min(self.order.len()) {
                        let path = &self.order[index];
                        if self.files[path].status == FilePatchStatus::Waiting {
                            self.queue(path.clone());
                        }
                    }
                }
                return;
            }
            Request::Load(path) => (path, FilePatchStatus::Waiting),
            Request::Retry(path) => (path, FilePatchStatus::Failed),
        };
        if self
            .files
            .get(&path)
            .is_some_and(|file| file.status == required)
        {
            self.queue(path);
        }
    }

    fn start_reads(&mut self) {
        let kind = self.preview.sources[self.source_index].kind.clone();
        while self.reads.len() < BATCH_SIZE {
            let Some(path) = self.queued.pop_front() else {
                break;
            };
            let Some(file) = self.files.get(&path) else {
                continue;
            };
            let mut input = self.input.clone();
            input.file = Some(ReviewDiffPreviewInputFile {
                path: path.clone(),
                previous_path: file.stat.previous_path.clone(),
                source_kind: match kind {
                    ReviewDiffPreviewSourceKind::BranchRange => {
                        ReviewDiffPreviewInputFileSourceKind::BranchRange
                    }
                    ReviewDiffPreviewSourceKind::WorkingTree => {
                        ReviewDiffPreviewInputFileSourceKind::WorkingTree
                    }
                    ReviewDiffPreviewSourceKind::Commit => {
                        ReviewDiffPreviewInputFileSourceKind::Commit
                    }
                },
            });
            let endpoint = self.endpoint.clone();
            let kind = kind.clone();
            self.reads.push(
                async move {
                    let result = read_file(&endpoint, input, kind, &path).await;
                    (path, result)
                }
                .boxed_local(),
            );
        }
    }

    pub async fn changed(&mut self) {
        let answer = async {
            if self.reads.is_empty() {
                return futures::future::pending().await;
            }
            self.reads.next().await
        };
        futures::select! {
            path = self.requests.next() => {
                if let Some(request) = path {
                    self.handle_request(request);
                }
            }
            answer = answer.fuse() => {
                if let Some((path, answer)) = answer
                    && let Some(file) = self.files.get_mut(&path)
                {
                    match answer {
                        Ok((patch, truncated)) => {
                            file.status = if truncated { FilePatchStatus::Truncated } else { FilePatchStatus::Ready };
                            file.patch = (!patch.is_empty()).then_some(patch);
                            self.rendered = None;
                        }
                        Err(_) => file.status = FilePatchStatus::Failed,
                    }
                }
            }
        }
        self.start_reads();
    }

    pub fn view(&self) -> FilePatchesView {
        FilePatchesView {
            states: Rc::new(
                self.files
                    .iter()
                    .map(|(path, file)| (path.clone(), file.status))
                    .collect(),
            ),
            initial_loading: self
                .order
                .iter()
                .take(BATCH_SIZE)
                .any(|path| self.files[path].status == FilePatchStatus::Loading),
            endpoint: self.endpoint.clone(),
            demand: self.demand.clone(),
        }
    }

    pub fn renderable(&mut self) -> Option<files::RenderablePatch> {
        if self.rendered.is_none() {
            let mut patch = String::new();
            for path in &self.order {
                let file = &self.files[path];
                if let Some(text) = &file.patch {
                    patch.push_str(text);
                    if !text.ends_with('\n') {
                        patch.push('\n');
                    }
                } else {
                    let previous = file.stat.previous_path.as_deref().unwrap_or(path);
                    let old = quote_path(&format!("a/{previous}"));
                    let new = quote_path(&format!("b/{path}"));
                    let _ = writeln!(patch, "diff --git {old} {new}");
                    if previous != path {
                        let _ = writeln!(
                            patch,
                            "similarity index 0%\nrename from {}\nrename to {}",
                            quote_path(previous),
                            quote_path(path)
                        );
                    }
                }
            }
            let source: Rc<str> = Rc::from(patch);
            let mut parsed = files::parse_patch_files(&source);
            for file in &mut parsed {
                if let Some(entry) = self.files.get(file.path()) {
                    file.additions = encoded(&entry.stat.additions);
                    file.deletions = encoded(&entry.stat.deletions);
                }
            }
            self.rendered = Some(files::RenderablePatch::Files(Rc::new(files::PatchFiles {
                source,
                files: parsed,
            })));
        }
        self.rendered.clone()
    }
}

async fn read_file(
    endpoint: &SessionEndpoint,
    input: ReviewDiffPreviewInput,
    kind: ReviewDiffPreviewSourceKind,
    path: &str,
) -> Result<(Rc<str>, bool), ClientError> {
    // The endpoint owns the session that produced the list. Its start gate refuses work
    // queued behind another file if that session was replaced before the request ran.
    let mut result = endpoint.call::<WsReviewGetDiffPreviewRpc>(input).await?;
    if !endpoint.is_active() {
        return Err(ClientError::Disconnected);
    }
    let source = result.sources.drain(..).find(|source| source.kind == kind);
    let Some(source) = source else {
        return Err(ClientError::InvalidPayload(
            "Diff no longer available. Refresh the comparison.".into(),
        ));
    };
    let mut patch = source.diff.as_str();
    if source.truncated {
        patch = files::complete_patch_prefix(patch);
    }
    let matching: String = files::parse_patch_files(patch)
        .into_iter()
        .filter(|file| file.path() == path)
        .map(|file| &patch[file.range])
        .collect();
    if !matching.is_empty() || source.truncated {
        return Ok((Rc::from(matching), source.truncated));
    }
    Err(ClientError::InvalidPayload(
        "Diff no longer available. Refresh the comparison.".into(),
    ))
}

fn quote_path(path: &str) -> String {
    let mut quoted = String::from("\"");
    for byte in path.bytes() {
        match byte {
            b'"' | b'\\' => {
                quoted.push('\\');
                quoted.push(char::from(byte));
            }
            b' '..=b'~' => quoted.push(char::from(byte)),
            _ => {
                let _ = write!(quoted, "\\{byte:03o}");
            }
        }
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::{permissions::SessionGrants, rpc, types::EnvironmentId};
    use serde_json::json;
    use t3_rpc::{ClientMessage, Exit, Frame, ServerMessage, codec};

    fn input(ignore: bool) -> ReviewDiffPreviewInput {
        serde_json::from_value(json!({"cwd":"/repo","ignoreWhitespace":ignore})).unwrap()
    }

    fn preview() -> ReviewDiffPreviewResult {
        serde_json::from_value(json!({"cwd":"/repo","generatedAt":"2026-12-01T00:00:00Z",
            "sources":[{"id":"branch-range","kind":"branch-range","title":"Git diff","baseRef":"main",
                "headRef":"feature","diff":"","diffHash":"hash","truncated":true,
                "files":[{"path":"a.rs","previousPath":null,"additions":1,"deletions":1}]}]
        })).unwrap()
    }

    fn grants() -> SessionGrants {
        SessionGrants {
            valid: true,
            scopes: ["filesystem:read".into()].into(),
        }
    }

    fn old_patches() -> FilePatches {
        let (sink, _) = mpsc::unbounded::<Frame>();
        let (_peer, incoming) = mpsc::unbounded::<Result<Frame, mpsc::SendError>>();
        let (endpoint, _) = rpc::session(sink, incoming, EnvironmentId("diff".into()), grants(), 0);
        let mut old = FilePatches::new(Rc::new(preview()), 0, input(false), endpoint, None);
        let file = old.files.get_mut("a.rs").unwrap();
        file.status = FilePatchStatus::Ready;
        file.patch = Some(Rc::from("previous comparison"));
        old
    }

    #[test]
    fn only_the_same_comparison_reuses_loaded_file_patches() {
        let old = old_patches();
        let retained = |preview| {
            FilePatches::new(
                Rc::new(preview),
                0,
                input(false),
                old.endpoint.clone(),
                Some(&old),
            )
            .files["a.rs"]
                .patch
                .clone()
        };
        let original = preview();
        assert_eq!(
            retained(original.clone()).as_deref(),
            Some("previous comparison")
        );
        let mut cwd = original.clone();
        cwd.cwd.0 = "/other".into();
        let mut kind = original.clone();
        kind.sources[0].kind = ReviewDiffPreviewSourceKind::WorkingTree;
        let mut base = original.clone();
        base.sources[0].base_ref.as_mut().unwrap().0 = "release".into();
        let mut head = original;
        head.sources[0].head_ref.as_mut().unwrap().0 = "next".into();
        for changed in [cwd, kind, base, head] {
            assert!(retained(changed).is_none());
        }
    }

    #[test]
    fn changing_whitespace_does_not_show_the_old_patch_while_a_new_one_is_pending() {
        let old = old_patches();
        let next = FilePatches::new(
            old.preview.clone(),
            0,
            input(true),
            old.endpoint.clone(),
            Some(&old),
        );
        assert_eq!(next.files["a.rs"].status, FilePatchStatus::Loading);
        assert!(next.files["a.rs"].patch.is_none());
    }

    #[test]
    fn initial_file_batch_uses_natural_path_order() {
        let old = old_patches();
        let mut preview = preview();
        let files = preview.sources[0].files.as_mut().unwrap();
        let seed = files.pop().unwrap();
        for suffix in [10, 2, 1, 11, 3] {
            let mut file = seed.clone();
            file.path = format!("src/file{suffix}.rs");
            files.push(file);
        }
        let next = FilePatches::new(
            Rc::new(preview),
            0,
            input(false),
            old.endpoint.clone(),
            None,
        );
        let view = next.view();
        assert_eq!(view.status("src/file2.rs"), Some(FilePatchStatus::Loading));
        assert_eq!(view.status("src/file11.rs"), Some(FilePatchStatus::Waiting));
    }

    #[test]
    fn distant_viewport_batches_share_the_four_read_limit() {
        let old = old_patches();
        let mut preview = preview();
        let files = preview.sources[0].files.as_mut().unwrap();
        let seed = files.pop().unwrap();
        for suffix in 1..=12 {
            let mut file = seed.clone();
            file.path = format!("file{suffix}.rs");
            files.push(file);
        }
        let mut next = FilePatches::new(
            Rc::new(preview),
            0,
            input(false),
            old.endpoint.clone(),
            None,
        );
        assert!(!next.view().waiting_near_viewport("file12.rs"));
        next.handle_request(Request::Near("file10.rs".into()));
        next.start_reads();
        assert_eq!(next.reads.len(), 4);
        assert_eq!(next.queued, ["file10.rs", "file11.rs", "file12.rs"]);
        assert_eq!(
            next.view().status("file5.rs"),
            Some(FilePatchStatus::Waiting)
        );
    }

    #[test]
    fn file_read_refuses_a_success_delivered_before_its_endpoint_closes() {
        futures::executor::block_on(async {
            let (sink, mut requests) = mpsc::unbounded::<Frame>();
            let (peer, incoming) = mpsc::unbounded::<Result<Frame, mpsc::SendError>>();
            let (endpoint, driver) =
                rpc::session(sink, incoming, EnvironmentId("diff".into()), grants(), 0);
            let mut input = input(false);
            input.file = Some(ReviewDiffPreviewInputFile {
                path: "a.rs".into(),
                previous_path: None,
                source_kind: ReviewDiffPreviewInputFileSourceKind::BranchRange,
            });
            let mut read = std::pin::pin!(read_file(
                &endpoint,
                input,
                ReviewDiffPreviewSourceKind::BranchRange,
                "a.rs"
            ));
            assert!(futures::poll!(read.as_mut()).is_pending());
            let serve = async move {
                let frame = requests.next().await.unwrap();
                let messages: Vec<ClientMessage> = codec::decode(&frame).unwrap();
                let Some(ClientMessage::Request(request)) = messages.into_iter().next() else {
                    panic!("expected a file patch request");
                };
                assert_eq!(request.payload["file"]["path"], "a.rs");
                let mut answer = preview();
                let source = &mut answer.sources[0];
                source.truncated = false;
                source.diff = "diff --git a/a.rs b/a.rs\n@@ -1 +1 @@\n-old\n+new\n".into();
                peer.unbounded_send(Ok(codec::encode(
                    &ServerMessage::<serde_json::Value>::Exit {
                        request_id: request.id,
                        exit: Exit::success(serde_json::to_value(answer).unwrap()),
                    },
                )
                .unwrap()))
                    .unwrap();
                // The driver delivers the terminal reply before observing the transport close.
                // Leave the file future suspended until that close invalidates its endpoint.
                drop(peer);
            };
            futures::join!(driver.run(futures::stream::pending(), || 0), serve);
            assert!(!endpoint.is_active());
            assert!(matches!(read.await, Err(ClientError::Disconnected)));
        });
    }
}
