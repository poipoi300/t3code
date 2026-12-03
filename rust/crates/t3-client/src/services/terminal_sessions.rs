//! The terminals of a thread, as the drawer, its panes and every other surface use them. Ports
//! of `packages/client-runtime/src/state/terminal.ts` (attach, observe, metadata, the commands
//! and their scheduling), `apps/web/src/state/terminalSessions.ts` (a shown terminal's combined
//! session, the known sessions), `apps/web/src/terminalUiStateStore.ts` (tabs and groups,
//! persisted, through `view_logic::shell::terminal_state`),
//! `components/terminal/useThreadTerminalActions.ts`, and the drawer's wiring in
//! `components/PersistentThreadTerminals.tsx`.
use super::{
    sessions::{EnvironmentStream, ServiceSession, SessionBoundAction},
    terminal::{
        AttachGenerations, DEFAULT_MAX_TERMINAL_BUFFER_BYTES, TerminalAttachResume,
        TerminalBufferState, TerminalGrid, TerminalOutputState, TerminalStatus,
        apply_terminal_metadata,
    },
};
use crate::{
    ClientError,
    composition::ClientRuntime,
    platform::{Platform, StorageArea, StorageKey, StorageWrite},
    rpc::{RpcCallError, RpcEndpoint, RpcMethod, SessionEndpoint},
    store::StoreSnapshot,
    types::{EnvironmentId, ThreadId, ThreadKey},
    view_logic::{
        session::terminal_drawer::{
            self as drawer, SessionMark, TerminalLabel, project_script_cwd,
            project_script_runtime_env, resolve_terminal_session_label, terminal_label,
        },
        shell::terminal_state::{STORAGE_KEY, TerminalState, TerminalStore},
    },
};
use futures::{
    FutureExt, StreamExt,
    channel::{mpsc, oneshot},
    future::{AbortHandle, Abortable, LocalBoxFuture},
    lock::Mutex,
    stream::LocalBoxStream,
};
use serde_json::Value;
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, VecDeque},
    rc::{Rc, Weak},
};
use t3_contracts::{
    auth::AuthEnvironmentScope,
    base_schemas::TrimmedNonEmptyString,
    rpc::{
        Empty, WsSubscribeTerminalMetadataRpc, WsTerminalAttachRpc, WsTerminalClearRpc,
        WsTerminalCloseRpc, WsTerminalObserveRpc, WsTerminalOpenRpc, WsTerminalResizeRpc,
        WsTerminalWriteRpc,
    },
    terminal::{
        TerminalAttachInput, TerminalAttachStreamEvent, TerminalCloseInput, TerminalOpenInput,
        TerminalResizeInput, TerminalSessionInput, TerminalSessionSnapshot, TerminalSummary,
        TerminalWriteInput,
    },
};

const RECORD_KIND: &str = "terminal-state";
const RECORD_VERSION: u32 = 1;

fn storage_key() -> StorageKey {
    StorageKey::new(RECORD_KIND, None, STORAGE_KEY)
}

fn text(value: &str) -> TrimmedNonEmptyString {
    TrimmedNonEmptyString(value.to_owned())
}

/// Coalescing change notices: each reader holds at most one pending notice.
#[derive(Default)]
struct Notifier(RefCell<Vec<mpsc::Sender<()>>>);
impl Notifier {
    fn subscribe(&self) -> LocalBoxStream<'static, ()> {
        let (sender, receiver) = mpsc::channel(0);
        self.0.borrow_mut().push(sender);
        receiver.boxed_local()
    }
    fn notify(&self) {
        self.0
            .borrow_mut()
            .retain_mut(|sender| match sender.try_send(()) {
                Ok(()) => true,
                Err(error) => !error.is_disconnected(),
            });
    }
}

#[derive(Default)]
struct UiState {
    store: TerminalStore,
    loaded: bool,
    /// Changed here before the saved state was read: the saved state does not replace it.
    dirty: bool,
}

type ResizeRequest = (SessionBoundAction<InputSlot>, TerminalGrid);
type ResizeSlots = Rc<RefCell<BTreeMap<InputSlot, Option<ResizeRequest>>>>;
type InputWrite = (
    LocalBoxFuture<'static, Result<(), ClientError>>,
    oneshot::Sender<Result<(), ClientError>>,
);
type InputSlot = (ThreadKey, String);

pub type DeferredTerminalClose =
    Box<dyn FnOnce() -> Result<LocalBoxFuture<'static, ()>, ClientError>>;

struct InputQueue {
    binding: SessionBoundAction<InputSlot>,
    waiting: RefCell<VecDeque<InputWrite>>,
    abort: AbortHandle,
    // Keep receiving restart and exit events while accepted input outlives a drawer mount.
    _session: Option<Rc<SessionShared>>,
}

/// Shared by every [`TerminalSessions`] handle of one runtime.
#[derive(Default)]
pub struct TerminalSessionsState {
    ui: RefCell<UiState>,
    ui_changes: Notifier,
    writes: Mutex<()>,
    metadata: RefCell<BTreeMap<EnvironmentId, Weak<MetadataShared>>>,
    sessions: RefCell<BTreeMap<String, Weak<SessionShared>>>,
    generations: Rc<RefCell<AttachGenerations>>,
    lifecycle: RefCell<BTreeMap<ThreadKey, Rc<Mutex<()>>>>,
    panel_ids: RefCell<BTreeMap<ThreadKey, Vec<String>>>,
    script_launch: RefCell<Option<Rc<ScriptLaunchContext>>>,
    input: RefCell<BTreeMap<InputSlot, Rc<InputQueue>>>,
    resizes: ResizeSlots,
}

impl TerminalSessionsState {
    fn cancel_input(&self, slot: &InputSlot) {
        if let Some(queue) = self.input.borrow_mut().remove(slot) {
            queue.waiting.borrow_mut().clear();
            queue.abort.abort();
        }
    }
}

/// Where a new terminal starts. Without one, the thread's project and worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchLocation {
    pub cwd: String,
    pub worktree_path: Option<String>,
}

struct ScriptLaunchContext {
    thread: ThreadKey,
    location: LaunchLocation,
    pending: Cell<bool>,
}

/// Discards an unacknowledged launch when its RPC fails or its owner goes away.
pub(crate) struct PendingScriptLaunch {
    state: Rc<TerminalSessionsState>,
    context: Option<Rc<ScriptLaunchContext>>,
}

impl PendingScriptLaunch {
    pub(crate) fn accept(mut self) {
        if let Some(context) = self.context.take() {
            context.pending.set(false);
        }
    }
}

impl Drop for PendingScriptLaunch {
    fn drop(&mut self) {
        let mut current = self.state.script_launch.borrow_mut();
        if self
            .context
            .as_ref()
            .zip(current.as_ref())
            .is_some_and(|(ours, active)| Rc::ptr_eq(ours, active))
        {
            current.take();
            drop(current);
            self.state.ui_changes.notify();
        }
    }
}

/// Where a shown terminal attaches: its launch directory and environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalLaunch {
    pub cwd: String,
    pub worktree_path: Option<String>,
    pub env: BTreeMap<String, String>,
}

/// Reconcile the currently mounted drawers against the open, live thread list.
pub fn mounted_drawer_threads(
    snapshot: &StoreSnapshot,
    current: &[ThreadKey],
    active: Option<&ThreadKey>,
    is_open: impl Fn(&ThreadKey) -> bool,
) -> Vec<ThreadKey> {
    use crate::view_logic::{
        chat_view::reconcile_mounted_terminal_thread_ids,
        shell::navigation::{legacy_thread_key, parse_legacy_thread_key},
    };

    let eligible = |key: &&ThreadKey| {
        is_open(key)
            && snapshot
                .environments
                .get(&key.environment)
                .and_then(|environment| environment.shell.snapshot.as_ref())
                .is_some_and(|shell| {
                    shell.threads.iter().any(|thread| {
                        thread.id == key.thread
                            && thread.archived_at.is_none()
                            && thread.deleted_at.is_none()
                    })
                })
    };
    let open: Vec<_> = current
        .iter()
        .filter(eligible)
        .map(legacy_thread_key)
        .collect();
    let active_open = active.is_some_and(|active| eligible(&active));
    let active = active.map(legacy_thread_key);
    let current: Vec<_> = current.iter().map(legacy_thread_key).collect();
    reconcile_mounted_terminal_thread_ids(&current, &open, active.as_deref(), active_open, None)
        .into_iter()
        .filter_map(|key| parse_legacy_thread_key(&key))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    New,
    Split,
    SplitVertical,
}

struct MetadataShared {
    /// Sorted by terminal id; `None` until the server's first snapshot, or without read access.
    summaries: RefCell<Option<Rc<[Rc<TerminalSummary>]>>>,
    changes: Notifier,
    driver: Cell<Option<AbortHandle>>,
}
impl Drop for MetadataShared {
    fn drop(&mut self) {
        if let Some(driver) = self.driver.take() {
            driver.abort();
        }
    }
}

/// The environment's known terminal sessions while held (`subscribeTerminalMetadata`).
#[derive(Clone)]
pub struct TerminalMetadataLease {
    shared: Rc<MetadataShared>,
}
impl TerminalMetadataLease {
    /// The thread's sessions in terminal-id order, `None` while unknown.
    pub fn sessions(&self, thread: &str) -> Option<Vec<Rc<TerminalSummary>>> {
        self.shared.summaries.borrow().as_ref().map(|all| {
            all.iter()
                .filter(|summary| summary.thread_id == thread)
                .cloned()
                .collect()
        })
    }
    pub fn summary(&self, thread: &str, terminal: &str) -> Option<Rc<TerminalSummary>> {
        self.shared
            .summaries
            .borrow()
            .as_ref()?
            .iter()
            .find(|summary| summary.thread_id == thread && summary.terminal_id == terminal)
            .cloned()
    }
    pub fn changes(&self) -> LocalBoxStream<'static, ()> {
        self.shared.changes.subscribe()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionMode {
    /// Operating the shell: `terminal.attach`.
    Attached,
    /// Reading it without operate permission: `terminal.observe`.
    Observing,
    /// Neither grant, or no session yet.
    Idle,
}

struct SessionShared {
    buffer: RefCell<TerminalBufferState>,
    failure: RefCell<Option<String>>,
    mode: Cell<SessionMode>,
    changes: Notifier,
    metadata: TerminalMetadataLease,
    slot: InputSlot,
    driver: Cell<Option<AbortHandle>>,
}
impl Drop for SessionShared {
    fn drop(&mut self) {
        if let Some(driver) = self.driver.take() {
            driver.abort();
        }
    }
}

/// What a shown terminal's session is, without its output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalSessionView {
    pub status: TerminalStatus,
    pub version: u64,
    pub error: Option<String>,
    pub grid: Option<TerminalGrid>,
    pub generation: u64,
    pub lifecycle_version: u64,
    pub has_running_subprocess: bool,
    pub mode: SessionMode,
    pub mark: SessionMark,
}

/// One shown terminal's session while held: attached to operate it, or observed read-only,
/// combined with its metadata summary. Readers of one launch share one subscription; a
/// reconnect resubscribes with `resume` and keeps the shown output until the new snapshot.
#[derive(Clone)]
pub struct TerminalSessionLease {
    shared: Rc<SessionShared>,
}
impl TerminalSessionLease {
    pub fn view(&self) -> TerminalSessionView {
        let buffer = self.shared.buffer.borrow();
        let summary = self
            .shared
            .metadata
            .summary(&self.shared.slot.0.thread.0, &self.shared.slot.1);
        let failure = self.shared.failure.borrow().clone();
        let status = if failure.is_some() {
            TerminalStatus::Error
        } else if buffer.version > 0 {
            buffer.status
        } else {
            summary
                .as_ref()
                .map_or(buffer.status, |summary| summary.status.into())
        };
        let error = failure.or_else(|| buffer.error.clone());
        TerminalSessionView {
            status,
            version: buffer.version,
            grid: buffer.grid,
            generation: buffer.output.generation,
            lifecycle_version: buffer.lifecycle_version,
            has_running_subprocess: summary.is_some_and(|summary| summary.has_running_subprocess),
            mode: self.shared.mode.get(),
            mark: SessionMark::of(buffer.version, &buffer.output, error.as_deref()),
            error,
        }
    }
    /// Reads the retained output in place: a caller reads only what it has not seen.
    pub fn with_output<R>(&self, read: impl FnOnce(&TerminalOutputState) -> R) -> R {
        read(&self.shared.buffer.borrow().output)
    }
    pub fn changes(&self) -> LocalBoxStream<'static, ()> {
        futures::stream::select(
            self.shared.changes.subscribe(),
            self.shared.metadata.changes(),
        )
        .boxed_local()
    }
}

/// What the drawer of one thread shows, composed from its tabs, the server's sessions and the
/// thread's project.
#[derive(Debug, Clone, PartialEq)]
pub struct TerminalDrawerView {
    pub key: ThreadKey,
    pub ui: TerminalState,
    pub can_operate: bool,
    /// The thread's project root; without one the drawer is not shown.
    pub project_root: Option<String>,
    pub cwd: Option<String>,
    pub worktree_path: Option<String>,
    pub runtime_env: BTreeMap<String, String>,
    /// The server's sessions of this thread, `None` while unknown.
    pub server_terminal_ids: Option<Vec<String>>,
    /// Persisted order while operating (known-session order changes on focus); the server's
    /// sessions for a read-only viewer.
    pub terminal_ids: Vec<String>,
    labels: BTreeMap<String, TerminalLabel>,
    launches: BTreeMap<String, TerminalLaunch>,
}
impl TerminalDrawerView {
    pub fn label(&self, terminal: &str) -> TerminalLabel {
        self.labels
            .get(terminal)
            .cloned()
            .unwrap_or_else(|| terminal_label(terminal))
    }
    /// Where `terminal` attaches: its session's own location, else the drawer's.
    pub fn launch(&self, terminal: &str) -> Option<TerminalLaunch> {
        self.launches.get(terminal).cloned().or_else(|| {
            Some(TerminalLaunch {
                cwd: self.cwd.clone()?,
                worktree_path: self.worktree_path.clone(),
                env: self.runtime_env.clone(),
            })
        })
    }
}

/// One thread's drawer while held: its view, and the reconciliation of its tabs with the
/// server's sessions (stopped with the lease).
pub struct TerminalDrawerLease {
    view: Rc<dyn Fn() -> TerminalDrawerView>,
    changes: Rc<dyn Fn() -> LocalBoxStream<'static, ()>>,
    reconcile: AbortHandle,
    _metadata: TerminalMetadataLease,
}
impl Drop for TerminalDrawerLease {
    fn drop(&mut self) {
        self.reconcile.abort();
    }
}
impl TerminalDrawerLease {
    pub fn view(&self) -> TerminalDrawerView {
        (self.view)()
    }
    pub fn changes(&self) -> LocalBoxStream<'static, ()> {
        (self.changes)()
    }
}

#[derive(Clone)]
pub struct TerminalSessions<P: Platform + Clone + 'static> {
    runtime: ClientRuntime<P>,
    platform: P,
    state: Rc<TerminalSessionsState>,
}

impl<P: Platform + Clone + 'static> TerminalSessions<P> {
    pub(crate) fn new(
        runtime: ClientRuntime<P>,
        platform: P,
        state: Rc<TerminalSessionsState>,
    ) -> Self {
        Self {
            runtime,
            platform,
            state,
        }
    }

    fn endpoint(&self, environment: &EnvironmentId) -> Result<SessionEndpoint, ClientError> {
        self.runtime
            .client(environment)
            .and_then(|client| client.session())
            .ok_or(ClientError::Disconnected)
    }

    /// The environment's current operate grant (`terminal:operate`), read at each use. The
    /// terminal methods carry no client-side guard (the server enforces them), so the web gates
    /// on the session's grants, as here.
    pub fn can_operate(&self, environment: &EnvironmentId) -> bool {
        self.endpoint(environment)
            .is_ok_and(|endpoint| grants(&endpoint, AuthEnvironmentScope::TerminalOperate))
    }

    /// The environment's current read grant (`terminal:read`, implied by operate).
    pub fn can_read(&self, environment: &EnvironmentId) -> bool {
        self.endpoint(environment)
            .is_ok_and(|endpoint| grants(&endpoint, AuthEnvironmentScope::TerminalRead))
    }

    // ---- Tabs and groups (terminalUiStateStore) ----

    /// Reads the saved tabs once; a change made before it finishes wins over the saved state.
    pub fn load(&self) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let service = self.clone();
        async move {
            if service.state.ui.borrow().loaded {
                return Ok(());
            }
            let bytes = service
                .platform
                .get(StorageArea::Ordinary, storage_key())
                .await?;
            let store = match bytes {
                None => TerminalStore::default(),
                Some(bytes) => {
                    let raw: Value = serde_json::from_slice(&bytes)?;
                    let payload = if raw.get("formatVersion").is_some() {
                        crate::persistence::decode_record::<Value>(
                            &bytes,
                            &storage_key(),
                            RECORD_VERSION,
                        )
                        .map_err(|error| ClientError::InvalidPayload(error.to_string()))?
                        .payload
                    } else {
                        raw
                    };
                    TerminalStore::decode(&payload.to_string())?
                }
            };
            let changed = {
                let mut ui = service.state.ui.borrow_mut();
                let replace = !ui.loaded && !ui.dirty;
                ui.loaded = true;
                if replace {
                    ui.store = store;
                }
                replace
            };
            if changed {
                service.state.ui_changes.notify();
            }
            Ok(())
        }
        .boxed_local()
    }

    pub fn ui_state(&self, key: &ThreadKey) -> TerminalState {
        self.state
            .ui
            .borrow()
            .store
            .by_thread
            .get(key)
            .cloned()
            .unwrap_or_default()
    }

    /// Threads whose drawer is open.
    pub fn open_threads(&self) -> Vec<ThreadKey> {
        self.state
            .ui
            .borrow()
            .store
            .by_thread
            .iter()
            .filter(|(_, state)| state.terminal_open)
            .map(|(key, _)| key.clone())
            .collect()
    }

    pub fn ui_changes(&self) -> LocalBoxStream<'static, ()> {
        self.state.ui_changes.subscribe()
    }

    fn update_ui(&self, update: impl FnOnce(&mut TerminalStore)) {
        let changed = {
            let mut ui = self.state.ui.borrow_mut();
            let before = (ui.store.by_thread.clone(), ui.store.suppressed.clone());
            update(&mut ui.store);
            let changed = before.0 != ui.store.by_thread || before.1 != ui.store.suppressed;
            ui.dirty |= changed;
            changed
        };
        if !changed {
            return;
        }
        self.state.ui_changes.notify();
        self.persist();
    }

    /// Writes the tabs as they are when the write starts; writes run one at a time, so the
    /// last state is the one kept.
    fn persist(&self) {
        let service = self.clone();
        let _ = self.runtime.spawn(
            async move {
                let _guard = service.state.writes.lock().await;
                let Ok(encoded) = service.state.ui.borrow().store.encode() else {
                    return;
                };
                let Ok(payload) = serde_json::from_str::<Value>(&encoded) else {
                    return;
                };
                let Ok(bytes) = crate::persistence::Record::new(
                    RECORD_KIND,
                    None,
                    STORAGE_KEY,
                    RECORD_VERSION,
                    payload,
                )
                .encode() else {
                    return;
                };
                let _ = service
                    .platform
                    .write(
                        StorageArea::Ordinary,
                        vec![StorageWrite {
                            key: storage_key(),
                            value: Some(bytes),
                        }],
                    )
                    .await;
            }
            .boxed_local(),
        );
    }

    pub fn set_open(&self, key: &ThreadKey, open: bool) {
        if !open {
            self.clear_script_launch(key);
        }
        self.update_ui(|store| store.set_open(key, open));
    }

    pub fn toggle(
        &self,
        key: &ThreadKey,
    ) -> Option<(
        String,
        LocalBoxFuture<'static, Result<TerminalSessionSnapshot, ClientError>>,
    )> {
        let ui = self.ui_state(key);
        let panel_ids = self
            .state
            .panel_ids
            .borrow()
            .get(key)
            .cloned()
            .unwrap_or_default();
        if !ui.terminal_open
            && !panel_ids.is_empty()
            && ui.terminal_ids.iter().all(|id| panel_ids.contains(id))
            && self.can_operate(&key.environment)
        {
            let metadata = self.metadata(&key.environment);
            if let Some(existing) = metadata
                .sessions(&key.thread.0)
                .into_iter()
                .flatten()
                .find(|session| !panel_ids.contains(&session.terminal_id))
            {
                self.ensure(key, &existing.terminal_id, true, true);
                return None;
            }
            // Opening an empty drawer first would insert term-1, which a panel may own.
            return self.launch_drawer_terminal(key, Placement::New, None);
        }
        self.set_open(key, !ui.terminal_open);
        None
    }
    pub fn set_height(&self, key: &ThreadKey, height: f64) {
        self.update_ui(|store| store.update(key, |state| state.set_height(height)));
    }
    pub fn place(&self, key: &ThreadKey, terminal: &str, placement: Placement) {
        let (split, vertical) = match placement {
            Placement::New => (false, false),
            Placement::Split => (true, false),
            Placement::SplitVertical => (true, true),
        };
        self.update_ui(|store| store.upsert(key, terminal, split, vertical));
    }
    pub fn ensure(&self, key: &ThreadKey, terminal: &str, open: bool, active: bool) {
        self.update_ui(|store| store.ensure(key, terminal, open, active));
    }
    pub fn activate(&self, key: &ThreadKey, terminal: &str) {
        self.update_ui(|store| store.update(key, |state| state.activate(terminal)));
    }
    /// Removes the tab and keeps stale metadata from bringing it back.
    pub fn close_tab(&self, key: &ThreadKey, terminal: &str) {
        self.update_ui(|store| store.close(key, terminal));
    }
    pub fn reconcile(&self, key: &ThreadKey, server_ids: &[String]) {
        self.update_ui(|store| store.reconcile(key, server_ids));
    }
    pub fn clear_ui(&self, key: &ThreadKey) {
        self.update_ui(|store| {
            store.by_thread.remove(key);
            store.suppressed.remove(key);
        });
    }
    pub fn retain_ui(&self, keys: &std::collections::BTreeSet<ThreadKey>) {
        self.update_ui(|store| store.retain(keys));
    }

    // ---- Server state (subscriptions) ----

    pub fn metadata(&self, environment: &EnvironmentId) -> TerminalMetadataLease {
        if let Some(shared) = self
            .state
            .metadata
            .borrow()
            .get(environment)
            .and_then(Weak::upgrade)
        {
            return TerminalMetadataLease { shared };
        }
        let shared = Rc::new(MetadataShared {
            summaries: RefCell::new(None),
            changes: Notifier::default(),
            driver: Cell::new(None),
        });
        let weak = Rc::downgrade(&shared);
        let connections = self
            .runtime
            .query_connections(environment)
            .map(|connection| connection.session)
            .boxed_local();
        let platform = self.platform.clone();
        let environment_id = environment.clone();
        let driver = self.runtime.spawn(
            async move {
                type Method = WsSubscribeTerminalMetadataRpc;
                let unreadable = weak.clone();
                let frames = EnvironmentStream::recovering(
                    environment_id,
                    connections,
                    &platform,
                    <Method as RpcMethod>::NAME,
                    move |session: &ServiceSession<SessionEndpoint>| {
                        if grants(&session.endpoint, AuthEnvironmentScope::TerminalRead) {
                            return session.endpoint.subscribe::<Method>(Empty {});
                        }
                        if let Some(shared) = unreadable.upgrade()
                            && shared.summaries.replace(None).is_some()
                        {
                            shared.changes.notify();
                        }
                        futures::stream::pending().boxed_local()
                    },
                );
                futures::pin_mut!(frames);
                let mut raw: Vec<TerminalSummary> = Vec::new();
                while let Some(frame) = frames.next().await {
                    let Some(shared) = weak.upgrade() else {
                        return;
                    };
                    // A failed stream keeps the last known sessions, as the web's atom does.
                    let Ok(event) = frame else { continue };
                    if shared.summaries.borrow().is_none() {
                        raw.clear();
                    }
                    apply_terminal_metadata(&mut raw, event);
                    let mut sorted: Vec<Rc<TerminalSummary>> =
                        raw.iter().cloned().map(Rc::new).collect();
                    sorted.sort_by(|left, right| {
                        drawer::compare_terminal_ids(&left.terminal_id, &right.terminal_id)
                    });
                    shared.summaries.replace(Some(sorted.into()));
                    shared.changes.notify();
                }
            }
            .boxed_local(),
        );
        shared.driver.set(Some(driver));
        let mut all = self.state.metadata.borrow_mut();
        all.retain(|_, lease| lease.strong_count() > 0);
        all.insert(environment.clone(), Rc::downgrade(&shared));
        TerminalMetadataLease { shared }
    }

    /// The attach input of a shown terminal, as the drawer's viewport builds it.
    pub fn attach_input(
        key: &ThreadKey,
        terminal: &str,
        launch: &TerminalLaunch,
    ) -> TerminalAttachInput {
        TerminalAttachInput {
            thread_id: text(&key.thread.0),
            terminal_id: text(terminal),
            cwd: Some(Some(text(&launch.cwd))),
            worktree_path: Some(launch.worktree_path.as_deref().map(text)),
            cols: None,
            rows: None,
            env: Some(Some(launch.env.clone())),
            provider_instance_id: None,
            stop_on_settle: None,
            restart_if_not_running: None,
            resume: None,
            max_history_bytes: None,
        }
    }

    /// One shown terminal's session. The mode follows each session's grants: attached with
    /// operate, observed with read only, idle (empty) with neither.
    pub fn session(
        &self,
        environment: &EnvironmentId,
        input: TerminalAttachInput,
    ) -> TerminalSessionLease {
        let identity = format!(
            "{}\u{0}{}",
            environment.0,
            serde_json::to_string(&input).unwrap_or_default()
        );
        if let Some(shared) = self
            .state
            .sessions
            .borrow()
            .get(&identity)
            .and_then(Weak::upgrade)
        {
            return TerminalSessionLease { shared };
        }
        let generations = self.state.generations.clone();
        let shared = Rc::new(SessionShared {
            buffer: RefCell::new(generations.borrow_mut().seed()),
            failure: RefCell::new(None),
            mode: Cell::new(SessionMode::Idle),
            changes: Notifier::default(),
            metadata: self.metadata(environment),
            slot: (
                ThreadKey {
                    environment: environment.clone(),
                    thread: ThreadId(input.thread_id.0.clone()),
                },
                input.terminal_id.0.clone(),
            ),
            driver: Cell::new(None),
        });
        let weak = Rc::downgrade(&shared);
        let input_state = Rc::downgrade(&self.state);
        let connections = self
            .runtime
            .query_connections(environment)
            .map(|connection| connection.session)
            .boxed_local();
        let platform = self.platform.clone();
        let environment_id = environment.clone();
        let driver = self.runtime.spawn(
            async move {
                let resume = Rc::new(RefCell::new(TerminalAttachResume::default()));
                let observe = TerminalSessionInput {
                    thread_id: input.thread_id.clone(),
                    terminal_id: input.terminal_id.clone(),
                };
                let moded = weak.clone();
                let seeds = generations.clone();
                let frames = EnvironmentStream::recovering(
                    environment_id,
                    connections,
                    &platform,
                    <WsTerminalAttachRpc as RpcMethod>::NAME,
                    move |session: &ServiceSession<SessionEndpoint>| {
                        let endpoint = &session.endpoint;
                        let mode = if grants(endpoint, AuthEnvironmentScope::TerminalOperate) {
                            SessionMode::Attached
                        } else if grants(endpoint, AuthEnvironmentScope::TerminalRead) {
                            SessionMode::Observing
                        } else {
                            SessionMode::Idle
                        };
                        if let Some(shared) = moded.upgrade() {
                            let before = shared.mode.replace(mode);
                            if mode == SessionMode::Idle && before != SessionMode::Idle {
                                shared.buffer.replace(seeds.borrow_mut().seed());
                                shared.failure.replace(None);
                            }
                            if before != mode {
                                shared.changes.notify();
                            }
                        }
                        match mode {
                            SessionMode::Attached => {
                                let replied = resume.clone();
                                endpoint
                                    .subscribe::<WsTerminalAttachRpc>(
                                        resume.borrow().input(input.clone()),
                                    )
                                    .inspect(move |frame| {
                                        if frame.is_ok() {
                                            replied.borrow_mut().received();
                                        }
                                    })
                                    .boxed_local()
                            }
                            SessionMode::Observing => {
                                endpoint.subscribe::<WsTerminalObserveRpc>(observe.clone())
                            }
                            SessionMode::Idle => futures::stream::pending().boxed_local(),
                        }
                    },
                );
                futures::pin_mut!(frames);
                while let Some(frame) = frames.next().await {
                    let Some(shared) = weak.upgrade() else {
                        return;
                    };
                    match frame {
                        Ok(event) => {
                            shared.failure.replace(None);
                            apply(&shared, &event, &generations);
                            if matches!(
                                event,
                                TerminalAttachStreamEvent::TerminalRestartedEvent(_)
                                    | TerminalAttachStreamEvent::TerminalExitedEvent(_)
                                    | TerminalAttachStreamEvent::TerminalClosedEvent(_)
                            ) && let Some(state) = input_state.upgrade()
                            {
                                state.cancel_input(&shared.slot);
                            }
                        }
                        Err(error) => {
                            shared.failure.replace(Some(error.to_string()));
                        }
                    }
                    shared.changes.notify();
                }
            }
            .boxed_local(),
        );
        shared.driver.set(Some(driver));
        let mut sessions = self.state.sessions.borrow_mut();
        sessions.retain(|_, lease| lease.strong_count() > 0);
        sessions.insert(identity, Rc::downgrade(&shared));
        TerminalSessionLease { shared }
    }

    // ---- Commands ----

    fn require_operate<M: RpcMethod>(endpoint: &SessionEndpoint) -> Result<(), ClientError> {
        if grants(endpoint, AuthEnvironmentScope::TerminalOperate) {
            Ok(())
        } else {
            Err(ClientError::PermissionDenied {
                method: M::NAME.into(),
            })
        }
    }

    /// `terminal.open`, `terminal.clear` and `terminal.close` of one thread run one at a time.
    fn lifecycle_lane(&self, key: &ThreadKey) -> Rc<Mutex<()>> {
        let mut lanes = self.state.lifecycle.borrow_mut();
        lanes.retain(|_, lane| Rc::strong_count(lane) > 1);
        lanes.entry(key.clone()).or_default().clone()
    }

    fn lifecycle<M>(
        &self,
        key: &ThreadKey,
        input: M::Input,
    ) -> LocalBoxFuture<'static, Result<M::Output, ClientError>>
    where
        M: RpcMethod + 'static,
        M::Input: 'static,
        M::Output: 'static,
    {
        let lane = self.lifecycle_lane(key);
        let service = self.clone();
        let key = key.clone();
        let binding = self
            .runtime
            .bind_action(&key.environment, key.clone())
            .map_err(|_| ClientError::Disconnected);
        async move {
            let binding = binding?;
            let _turn = lane.lock().await;
            let endpoint = binding
                .endpoint(&service.runtime, Some(&key))
                .map_err(|_| ClientError::Cancelled)?;
            Self::require_operate::<M>(&endpoint)?;
            endpoint
                .command::<M>(input)
                .await
                .map_err(RpcCallError::into_client_error)
        }
        .boxed_local()
    }

    pub fn open(
        &self,
        key: &ThreadKey,
        input: TerminalOpenInput,
    ) -> LocalBoxFuture<'static, Result<TerminalSessionSnapshot, ClientError>> {
        self.lifecycle::<WsTerminalOpenRpc>(key, input)
    }

    /// Queue input immediately and return its result. A terminal's writes keep their order
    /// even when its viewport is hidden while a write is in flight.
    pub fn write(
        &self,
        key: &ThreadKey,
        terminal: &str,
        data: String,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        self.enqueue_input::<WsTerminalWriteRpc>(
            (key.clone(), terminal.to_owned()),
            TerminalWriteInput {
                thread_id: text(&key.thread.0),
                terminal_id: text(terminal),
                data,
            },
            None,
        )
    }

    fn enqueue_input<M: RpcMethod<Output = ()> + 'static>(
        &self,
        slot: InputSlot,
        input: M::Input,
        lifecycle: Option<Rc<Mutex<()>>>,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>>
    where
        M::Input: 'static,
    {
        let Ok(binding) = self.runtime.bind_action(&slot.0.environment, slot.clone()) else {
            return futures::future::ready(Err(ClientError::Disconnected)).boxed_local();
        };
        let initial = binding
            .endpoint(&self.runtime, Some(&slot))
            .and_then(|endpoint| Self::require_operate::<M>(&endpoint));
        if let Err(error) = initial {
            return futures::future::ready(Err(error)).boxed_local();
        }
        let queued = binding.clone();
        let queued_slot = slot.clone();
        let runtime = self.runtime.clone();
        let command = async move {
            let _turn = match &lifecycle {
                Some(lifecycle) => Some(lifecycle.lock().await),
                None => None,
            };
            let endpoint = queued
                .endpoint(&runtime, Some(&queued_slot))
                .map_err(|_| ClientError::Cancelled)?;
            Self::require_operate::<M>(&endpoint)?;
            endpoint
                .command::<M>(input)
                .await
                .map_err(RpcCallError::into_client_error)
        }
        .boxed_local();
        let (reply, result) = oneshot::channel();
        let existing = self.state.input.borrow().get(&slot).cloned();
        if let Some(queue) = existing.filter(|queue| queue.binding == binding) {
            queue.waiting.borrow_mut().push_back((command, reply));
        } else {
            self.state.cancel_input(&slot);
            let session = self
                .state
                .sessions
                .borrow()
                .values()
                .filter_map(Weak::upgrade)
                .find(|session| session.slot == slot);
            let (abort, registration) = AbortHandle::new_pair();
            let queue = Rc::new(InputQueue {
                binding,
                waiting: RefCell::new(VecDeque::from([(command, reply)])),
                abort,
                _session: session,
            });
            self.state
                .input
                .borrow_mut()
                .insert(slot.clone(), queue.clone());
            let state = self.state.clone();
            self.runtime.spawn(
                async move {
                    let worker = async {
                        loop {
                            let next = queue.waiting.borrow_mut().pop_front();
                            let Some((command, reply)) = next else { break };
                            let _ = reply.send(command.await);
                        }
                    };
                    if Abortable::new(worker, registration).await.is_ok() {
                        state.input.borrow_mut().remove(&slot);
                    }
                }
                .boxed_local(),
            );
        }
        async move { result.await.unwrap_or(Err(ClientError::Cancelled)) }.boxed_local()
    }

    pub fn clear(
        &self,
        key: &ThreadKey,
        terminal: &str,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let service = self.clone();
        let slot = (key.clone(), terminal.to_owned());
        let input = TerminalSessionInput {
            thread_id: text(&key.thread.0),
            terminal_id: text(terminal),
        };
        async move {
            let lifecycle = service.lifecycle_lane(&slot.0);
            service
                .enqueue_input::<WsTerminalClearRpc>(slot, input, Some(lifecycle))
                .await
        }
        .boxed_local()
    }

    pub fn close(
        &self,
        key: &ThreadKey,
        terminal: &str,
        delete_history: bool,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let lane = self.lifecycle_lane(key);
        let service = self.clone();
        let slot = (key.clone(), terminal.to_owned());
        let binding = self
            .runtime
            .bind_action(&key.environment, slot.clone())
            .map_err(|_| ClientError::Disconnected);
        let input = TerminalCloseInput {
            thread_id: text(&key.thread.0),
            terminal_id: Some(Some(text(terminal))),
            delete_history: delete_history.then_some(Some(true)),
        };
        async move {
            let binding = binding?;
            let _turn = lane.lock().await;
            let endpoint = binding
                .endpoint(&service.runtime, Some(&slot))
                .map_err(|_| ClientError::Cancelled)?;
            Self::require_operate::<WsTerminalCloseRpc>(&endpoint)?;
            if let Some(queue) = service.state.input.borrow().get(&slot) {
                queue.waiting.borrow_mut().clear();
            }
            endpoint
                .command::<WsTerminalCloseRpc>(input)
                .await
                .map_err(RpcCallError::into_client_error)
        }
        .boxed_local()
    }

    /// Resizes a terminal. While one resize of it is in flight, only the latest next grid is
    /// sent after it.
    pub fn resize(
        &self,
        key: &ThreadKey,
        terminal: &str,
        grid: TerminalGrid,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let slot = (key.clone(), terminal.to_owned());
        let Ok(binding) = self.runtime.bind_action(&key.environment, slot.clone()) else {
            return futures::future::ready(Err(ClientError::Disconnected)).boxed_local();
        };
        let request = (binding, grid);
        {
            let mut slots = self.state.resizes.borrow_mut();
            if let Some(pending) = slots.get_mut(&slot) {
                *pending = Some(request);
                return futures::future::ready(Ok(())).boxed_local();
            }
            slots.insert(slot.clone(), None);
        }
        struct Release(ResizeSlots, InputSlot);
        impl Drop for Release {
            fn drop(&mut self) {
                self.0.borrow_mut().remove(&self.1);
            }
        }
        let release = Release(self.state.resizes.clone(), slot);
        let service = self.clone();
        async move {
            let mut request = request;
            loop {
                let (binding, grid) = request;
                let result = async {
                    let endpoint = binding
                        .endpoint(&service.runtime, Some(&release.1))
                        .map_err(|_| ClientError::Cancelled)?;
                    Self::require_operate::<WsTerminalResizeRpc>(&endpoint)?;
                    endpoint
                        .command::<WsTerminalResizeRpc>(TerminalResizeInput {
                            thread_id: text(&release.1.0.thread.0),
                            terminal_id: text(&release.1.1),
                            cols: grid.cols,
                            rows: grid.rows,
                        })
                        .await
                        .map_err(RpcCallError::into_client_error)
                }
                .await;
                let next = release
                    .0
                    .borrow_mut()
                    .get_mut(&release.1)
                    .and_then(Option::take);
                match next {
                    Some(newer) => request = newer,
                    None => return result,
                }
            }
        }
        .boxed_local()
    }

    /// Ends a session and deletes its history. A failed close falls back to typing `exit`.
    pub fn close_session(&self, key: &ThreadKey, terminal: &str) -> LocalBoxFuture<'static, ()> {
        if !self.can_operate(&key.environment) {
            return futures::future::ready(()).boxed_local();
        }
        let service = self.clone();
        let slot = (key.clone(), terminal.to_owned());
        let binding = self.runtime.bind_action(&key.environment, slot.clone());
        let close = self.close(key, terminal, true);
        async move {
            if let Err(error) = close.await
                && !matches!(error, ClientError::Cancelled)
                && binding.is_ok_and(|binding| binding.is_current(&service.runtime, &slot))
            {
                let _ = service.write(&slot.0, &slot.1, "exit\n".into()).await;
            }
        }
        .boxed_local()
    }

    // ---- The drawer (PersistentThreadTerminalDrawer, useThreadTerminalActions) ----

    fn project(&self, key: &ThreadKey) -> Option<(String, Option<String>)> {
        let context = self.runtime.git_panel().workspace_context(key, None)?;
        Some((
            context.project.workspace_root.0.clone(),
            context.worktree_path,
        ))
    }

    pub fn set_panel_ids(&self, key: &ThreadKey, ids: Vec<String>) {
        let mut current = self.state.panel_ids.borrow_mut();
        if current.get(key).map(Vec::as_slice).unwrap_or_default() == ids {
            return;
        }
        if ids.is_empty() {
            current.remove(key);
        } else {
            current.insert(key.clone(), ids);
        }
        self.state.ui_changes.notify();
    }

    pub fn place_script_terminal(&self, key: &ThreadKey, terminal: &str, location: LaunchLocation) {
        self.set_script_launch(key, location, false);
        self.place(key, terminal, Placement::New);
    }

    /// Makes the checkout available before the open without mounting an attachable tab.
    pub(crate) fn stage_script_launch(
        &self,
        key: &ThreadKey,
        location: LaunchLocation,
    ) -> PendingScriptLaunch {
        let context = self.set_script_launch(key, location, true);
        self.state.ui_changes.notify();
        PendingScriptLaunch {
            state: self.state.clone(),
            context,
        }
    }

    fn set_script_launch(
        &self,
        key: &ThreadKey,
        location: LaunchLocation,
        pending: bool,
    ) -> Option<Rc<ScriptLaunchContext>> {
        let context = (self.default_launch_location(key).as_ref() != Some(&location)).then(|| {
            Rc::new(ScriptLaunchContext {
                thread: key.clone(),
                location,
                pending: Cell::new(pending),
            })
        });
        self.state.script_launch.replace(context.clone());
        context
    }

    pub fn clear_script_launch(&self, key: &ThreadKey) {
        let mut current = self.state.script_launch.borrow_mut();
        if current
            .as_ref()
            .is_some_and(|context| &context.thread == key)
        {
            current.take();
            self.state.ui_changes.notify();
        }
    }

    fn script_location(&self, key: &ThreadKey) -> Option<LaunchLocation> {
        let context = self
            .state
            .script_launch
            .borrow()
            .as_ref()
            .filter(|context| &context.thread == key)
            .cloned()?;
        if (!context.pending.get() && !self.ui_state(key).terminal_open)
            || self.default_launch_location(key).as_ref() == Some(&context.location)
        {
            self.clear_script_launch(key);
            return None;
        }
        Some(context.location.clone())
    }

    pub fn default_launch_location(&self, key: &ThreadKey) -> Option<LaunchLocation> {
        let (root, worktree) = self.project(key)?;
        Some(LaunchLocation {
            cwd: project_script_cwd(&root, worktree.as_deref()),
            worktree_path: worktree,
        })
    }

    /// A free terminal id for the thread, against its known sessions, its tabs and `panel`.
    pub fn allocate_terminal_id(&self, key: &ThreadKey, panel: &[String]) -> String {
        let known = self
            .state
            .metadata
            .borrow()
            .get(&key.environment)
            .and_then(Weak::upgrade)
            .and_then(|shared| TerminalMetadataLease { shared }.sessions(&key.thread.0))
            .map(|sessions| {
                sessions
                    .iter()
                    .map(|summary| summary.terminal_id.clone())
                    .collect::<Vec<_>>()
            });
        let drawer_ids = self.ui_state(key).terminal_ids;
        let mut panel_ids = self
            .state
            .panel_ids
            .borrow()
            .get(key)
            .cloned()
            .unwrap_or_default();
        panel_ids.extend_from_slice(panel);
        let platform = self.platform.clone();
        drawer::allocate_terminal_id(
            known.as_deref(),
            &drawer_ids,
            &panel_ids,
            self.can_read(&key.environment),
            move || {
                crate::operations::allocate_command_id(&platform, None)
                    .map(|id| id.0)
                    .unwrap_or_default()
            },
        )
    }

    /// Places a new terminal and opens its shell. `place` runs before the open resolves, so
    /// the destination mounts first. `None` without operate permission or a project.
    pub fn launch(
        &self,
        key: &ThreadKey,
        place: impl FnOnce(&str),
        location: Option<LaunchLocation>,
        extra_env: Option<&BTreeMap<String, String>>,
    ) -> Option<(
        String,
        LocalBoxFuture<'static, Result<TerminalSessionSnapshot, ClientError>>,
    )> {
        if !self.can_operate(&key.environment) {
            return None;
        }
        let (root, _) = self.project(key)?;
        let location = location.or_else(|| self.default_launch_location(key))?;
        let terminal = self.allocate_terminal_id(key, &[]);
        place(&terminal);
        let opened = self.open(
            key,
            TerminalOpenInput {
                thread_id: text(&key.thread.0),
                terminal_id: text(&terminal),
                cwd: text(&location.cwd),
                worktree_path: location
                    .worktree_path
                    .as_deref()
                    .map(|path| Some(text(path))),
                cols: None,
                rows: None,
                env: Some(Some(project_script_runtime_env(
                    &root,
                    location.worktree_path.as_deref(),
                    extra_env,
                ))),
                provider_instance_id: None,
                stop_on_settle: None,
            },
        );
        Some((terminal, opened))
    }

    /// A drawer action: a new tab, or a split of the active group.
    pub fn launch_drawer_terminal(
        &self,
        key: &ThreadKey,
        placement: Placement,
        location: Option<LaunchLocation>,
    ) -> Option<(
        String,
        LocalBoxFuture<'static, Result<TerminalSessionSnapshot, ClientError>>,
    )> {
        let service = self.clone();
        let target = key.clone();
        self.launch(
            key,
            move |terminal| service.place(&target, terminal, placement),
            location.or_else(|| self.script_location(key)),
            None,
        )
    }

    /// Captures the tab before asking whether to close its terminal.
    pub fn prepare_drawer_terminal_close(
        &self,
        key: &ThreadKey,
        terminal: &str,
    ) -> DeferredTerminalClose {
        let service = self.clone();
        let slot = (key.clone(), terminal.to_owned());
        let binding = self.runtime.bind_action(&key.environment, slot.clone());
        Box::new(move || {
            let exists = service.ui_state(&slot.0).terminal_ids.contains(&slot.1);
            binding?.check(&service.runtime, exists.then_some(&slot))?;
            service
                .close_drawer_terminal(&slot.0, &slot.1)
                .ok_or_else(|| ClientError::PermissionDenied {
                    method: WsTerminalCloseRpc::NAME.into(),
                })
        })
    }

    /// Bind a panel close before the confirmation can outlive the connection.
    pub fn prepare_panel_terminal_close(
        &self,
        key: &ThreadKey,
        terminal: &str,
    ) -> DeferredTerminalClose {
        let service = self.clone();
        let slot = (key.clone(), terminal.to_owned());
        let binding = self.runtime.bind_action(&key.environment, slot.clone());
        Box::new(move || {
            let exists = service
                .state
                .panel_ids
                .borrow()
                .get(&slot.0)
                .is_some_and(|ids| ids.contains(&slot.1));
            binding?.check(&service.runtime, exists.then_some(&slot))?;
            if !service.can_operate(&slot.0.environment) {
                return Err(ClientError::PermissionDenied {
                    method: WsTerminalCloseRpc::NAME.into(),
                });
            }
            let closing = service.close_session(&slot.0, &slot.1);
            Ok(async move {
                service.close_tab(&slot.0, &slot.1);
                closing.await;
            }
            .boxed_local())
        })
    }

    /// Closes a drawer tab: its session ends and its history goes.
    pub fn close_drawer_terminal(
        &self,
        key: &ThreadKey,
        terminal: &str,
    ) -> Option<LocalBoxFuture<'static, ()>> {
        if !self.can_operate(&key.environment) {
            return None;
        }
        let closing = self.close_session(key, terminal);
        self.close_tab(key, terminal);
        Some(closing)
    }

    fn drawer_view(
        &self,
        key: &ThreadKey,
        metadata: &TerminalMetadataLease,
        launch: Option<&LaunchLocation>,
        panel: bool,
    ) -> TerminalDrawerView {
        let override_location = self.script_location(key);
        let launch = launch.or(override_location.as_ref());
        let ui = self.ui_state(key);
        let can_operate = self.can_operate(&key.environment);
        let project = self.project(key);
        let panel_ids = self.state.panel_ids.borrow();
        let excluded = |terminal: &String| {
            !panel && panel_ids.get(key).is_some_and(|ids| ids.contains(terminal))
        };
        let sessions = metadata.sessions(&key.thread.0).map(|mut sessions| {
            sessions.retain(|summary| !excluded(&summary.terminal_id));
            sessions
        });
        let mut labels = BTreeMap::new();
        let mut launches = BTreeMap::new();
        for summary in sessions.iter().flatten() {
            labels.insert(
                summary.terminal_id.clone(),
                resolve_terminal_session_label(&summary.terminal_id, Some(&summary.label)),
            );
            if let Some((root, _)) = &project {
                let worktree = match launch {
                    Some(launch) => launch.worktree_path.clone(),
                    None => summary.worktree_path.as_ref().map(|path| path.0.clone()),
                };
                launches.insert(
                    summary.terminal_id.clone(),
                    TerminalLaunch {
                        cwd: launch
                            .map_or_else(|| summary.cwd.clone(), |launch| launch.cwd.clone()),
                        env: project_script_runtime_env(root, worktree.as_deref(), None),
                        worktree_path: worktree,
                    },
                );
            }
        }
        let server_terminal_ids: Option<Vec<String>> = sessions.as_ref().map(|sessions| {
            sessions
                .iter()
                .map(|summary| summary.terminal_id.clone())
                .collect()
        });
        let (project_root, cwd, worktree_path, runtime_env) = match &project {
            None => (None, None, None, BTreeMap::new()),
            Some((root, thread_worktree)) => {
                let worktree = match launch {
                    Some(launch) => launch.worktree_path.clone(),
                    None => thread_worktree.clone(),
                };
                let cwd = launch.map_or_else(
                    || project_script_cwd(root, worktree.as_deref()),
                    |launch| launch.cwd.clone(),
                );
                let env = project_script_runtime_env(root, worktree.as_deref(), None);
                (Some(root.clone()), Some(cwd), worktree, env)
            }
        };
        TerminalDrawerView {
            key: key.clone(),
            terminal_ids: if can_operate {
                ui.terminal_ids
                    .iter()
                    .filter(|id| !excluded(id))
                    .cloned()
                    .collect()
            } else {
                server_terminal_ids.clone().unwrap_or_default()
            },
            ui,
            can_operate,
            project_root,
            cwd,
            worktree_path,
            runtime_env,
            server_terminal_ids,
            labels,
            launches,
        }
    }

    /// Adopts the server's sessions as the thread's tabs when the two diverge, except while
    /// the server still lags tabs opened here.
    fn reconcile_drawer(&self, key: &ThreadKey, metadata: &TerminalMetadataLease) {
        let panel_ids = self.state.panel_ids.borrow();
        let server: Vec<String> = metadata
            .sessions(&key.thread.0)
            .unwrap_or_default()
            .iter()
            .filter(|summary| {
                !panel_ids
                    .get(key)
                    .is_some_and(|ids| ids.contains(&summary.terminal_id))
            })
            .map(|summary| summary.terminal_id.clone())
            .collect();
        drop(panel_ids);
        let client = self.ui_state(key).terminal_ids;
        if drawer::should_reconcile_terminal_ids(&server, &client) {
            self.reconcile(key, &server);
        }
    }

    /// One thread's drawer. `launch` overrides where new terminals start (a script run's).
    pub fn drawer(&self, key: &ThreadKey, launch: Option<LaunchLocation>) -> TerminalDrawerLease {
        self.drawer_or_panel(key, launch, false)
    }

    /// A right-panel terminal reads the same location and labels without owning drawer tabs.
    pub fn panel_terminals(&self, key: &ThreadKey) -> TerminalDrawerLease {
        self.drawer_or_panel(key, None, true)
    }

    fn drawer_or_panel(
        &self,
        key: &ThreadKey,
        launch: Option<LaunchLocation>,
        panel: bool,
    ) -> TerminalDrawerLease {
        let metadata = self.metadata(&key.environment);
        let service = self.clone();
        let reconcile = if panel {
            AbortHandle::new_pair().0
        } else {
            let service = self.clone();
            let key = key.clone();
            let metadata = metadata.clone();
            let changes = futures::stream::select(service.ui_changes(), metadata.changes());
            self.runtime.spawn(
                async move {
                    service.reconcile_drawer(&key, &metadata);
                    futures::pin_mut!(changes);
                    while changes.next().await.is_some() {
                        service.reconcile_drawer(&key, &metadata);
                    }
                }
                .boxed_local(),
            )
        };
        let view = {
            let key = key.clone();
            let metadata = metadata.clone();
            Rc::new(move || service.drawer_view(&key, &metadata, launch.as_ref(), panel))
        };
        let changes = {
            let service = self.clone();
            let metadata = metadata.clone();
            let environment = key.environment.clone();
            Rc::new(move || {
                let store = service
                    .runtime
                    .store()
                    .subscribe_environment(&environment)
                    .map(|_| ());
                futures::stream::select(
                    futures::stream::select(service.ui_changes(), metadata.changes()),
                    store,
                )
                .boxed_local()
            })
        };
        TerminalDrawerLease {
            view,
            changes,
            reconcile,
            _metadata: metadata,
        }
    }
}

fn grants(endpoint: &SessionEndpoint, scope: AuthEnvironmentScope) -> bool {
    endpoint.grants_scope(scope) == Some(true)
}

fn apply(
    shared: &SessionShared,
    event: &TerminalAttachStreamEvent,
    generations: &RefCell<AttachGenerations>,
) {
    shared.buffer.borrow_mut().apply(
        event,
        DEFAULT_MAX_TERMINAL_BUFFER_BYTES,
        &mut generations.borrow_mut(),
    );
}

#[cfg(test)]
mod drawer_slots_tests {
    use super::*;
    use crate::{ClientStore, testing::environment::shell};

    fn keys(count: usize) -> (StoreSnapshot, Vec<ThreadKey>) {
        let store = ClientStore::default();
        let environment = EnvironmentId("terminal-env".into());
        let session = store.begin_session(environment.clone());
        let keys: Vec<_> = (0..count)
            .map(|index| ThreadKey {
                environment: environment.clone(),
                thread: ThreadId(format!("thread-{index}")),
            })
            .collect();
        let rows: Vec<_> = keys
            .iter()
            .map(|key| (key.thread.0.as_str(), "Thread"))
            .collect();
        store.apply_shell(
            &environment,
            session,
            vec![
                serde_json::from_value(
                    serde_json::json!({"kind":"snapshot","snapshot":shell(&rows)}),
                )
                .expect("fixture shell"),
            ],
        );
        (store.snapshot(), keys)
    }

    #[test]
    fn drawer_slots_keep_open_threads_in_visit_order() {
        let (snapshot, keys) = keys(2);
        let first = mounted_drawer_threads(&snapshot, &[], Some(&keys[0]), |_| true);
        let next = mounted_drawer_threads(&snapshot, &first, Some(&keys[1]), |_| true);
        assert_eq!(next, keys);
        let back = mounted_drawer_threads(&snapshot, &next, Some(&keys[0]), |_| true);
        assert_eq!(back, [keys[1].clone(), keys[0].clone()]);
    }

    #[test]
    fn drawer_slots_cap_the_hidden_threads() {
        let (snapshot, keys) = keys(12);
        let before = mounted_drawer_threads(&snapshot, &keys[..10], Some(&keys[10]), |_| true);
        assert_eq!(before, keys[..11]);
        let after = mounted_drawer_threads(&snapshot, &before, Some(&keys[11]), |_| true);
        assert_eq!(after, keys[1..]);
    }

    #[test]
    fn drawer_slots_release_closed_and_archived_threads() {
        let (mut snapshot, keys) = keys(3);
        let environment = Rc::make_mut(
            snapshot
                .environments
                .get_mut(&keys[0].environment)
                .expect("environment"),
        );
        let shell = Rc::make_mut(
            Rc::make_mut(&mut environment.shell)
                .snapshot
                .as_mut()
                .expect("shell"),
        );
        let archived = shell.threads.remove(0);
        shell.archived_threads.push(archived);
        let after = mounted_drawer_threads(&snapshot, &keys, Some(&keys[2]), |key| key != &keys[1]);
        assert_eq!(after, keys[2..]);
        // Either guard is required, independently of the other's input.
        assert_eq!(
            mounted_drawer_threads(&snapshot, &keys, Some(&keys[2]), |_| true),
            keys[1..]
        );
    }
}
