//! The repository preview's file list and the patches requested at the viewport boundary.

use super::{files, service::encoded};
use crate::{
    ClientError,
    rpc::{RpcEndpoint, SessionEndpoint},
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
    boundary: Option<String>,
    endpoint: SessionEndpoint,
    demand: Rc<mpsc::UnboundedSender<Request>>,
}

impl fmt::Debug for FilePatchesView {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FilePatchesView")
            .field("states", &self.states)
            .field("boundary", &self.boundary)
            .finish_non_exhaustive()
    }
}

impl PartialEq for FilePatchesView {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.demand, &other.demand)
            && self.states == other.states
            && self.boundary == other.boundary
    }
}

impl FilePatchesView {
    pub fn status(&self, path: &str) -> Option<FilePatchStatus> {
        self.states.get(path).copied()
    }

    pub fn boundary(&self) -> Option<&str> {
        self.boundary.as_deref()
    }

    /// The first unsettled file is near the viewport. Load the next batch.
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
        order.sort_by_cached_key(|path| path.to_lowercase());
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

    fn boundary(&self) -> Option<usize> {
        let first = self.order.iter().position(|path| {
            matches!(
                self.files[path].status,
                FilePatchStatus::Waiting | FilePatchStatus::Loading
            )
        })?;
        (self.files[&self.order[first]].status == FilePatchStatus::Waiting).then_some(first)
    }

    fn handle_request(&mut self, request: Request) {
        let (path, required) = match request {
            Request::Near(path) => {
                if let Some(first) = self.boundary()
                    && self.order[first] == path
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
                            if !patch.is_empty() {
                                file.patch = Some(patch);
                            }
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
            boundary: self.boundary().map(|index| self.order[index].clone()),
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
    let parsed = files::parse_patch_files(patch);
    let file = parsed.into_iter().find(|file| file.path() == path);
    if let Some(file) = file {
        return Ok((Rc::from(&patch[file.range]), source.truncated));
    }
    if source.truncated {
        return Ok((Rc::from(""), true));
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
