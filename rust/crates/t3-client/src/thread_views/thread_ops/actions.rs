use super::{ThreadOperations, menu};
use crate::{
    ClientError,
    operations::{
        CommandOutcome, CommandStatus, OUTBOX_NAMESPACE, OperationQueue, StoreProgress,
        THREAD_OUTBOX_NAMESPACE, decode_stored_operation, warn_outbox,
    },
    optimistic::{ProjectionKey, ThreadLifecycleAction, ThreadLifecycleIntent, ViewChange},
    platform::{
        Platform, Storage, StorageArea, StorageCondition, StorageKey, StorageTransaction,
        StorageWrite,
    },
    rpc::{RpcCallError, RpcEndpoint, RpcMethod, SessionEndpoint},
    services::sessions::SessionBoundAction,
    thread_views::threads::archived::current_live_shell,
    types::{EnvironmentId, ThreadKey},
};
use futures::{FutureExt, StreamExt, future::LocalBoxFuture, stream::LocalBoxStream};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};
use t3_contracts::{
    orchestration_v2::*,
    rpc::{
        Empty, RpcMethod as _, WsOrchestrationV2DispatchCommandRpc,
        WsOrchestrationV2GetArchivedShellSnapshotRpc,
    },
    wire::WireDateTime,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Action {
    Rename(String),
    Archive,
    Unarchive,
    Delete,
    Lifecycle(ThreadLifecycleAction),
    MarkRead,
    MarkUnread,
    RegenerateTitle,
    CloseGuestShare,
    /// The owner declines a guest's pending message (`thread.guest-message.dismiss`).
    DismissGuestMessage(t3_contracts::base_schemas::GuestMessageId),
    /// The owner accepts it: a `message.dispatch` that names the guest message, so the server
    /// supplies the words and files, queued after the active run.
    SendGuestMessage(t3_contracts::base_schemas::GuestMessageId),
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Intent {
    key: ThreadKey,
    action: Action,
    now: WireDateTime,
    now_ms: u64,
}

pub(crate) fn is_legacy_thread_action(key: &StorageKey, bytes: &[u8]) -> bool {
    key.namespace == OUTBOX_NAMESPACE && saved_action_status(key, bytes).is_some()
}

fn saved_action_status(key: &StorageKey, bytes: &[u8]) -> Option<CommandStatus> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum SavedChange {
        Action(Box<Intent>),
        Control(()),
    }

    let record = decode_stored_operation::<SavedChange>(key, bytes).ok()?;
    match (record.change.apply, record.change.revert) {
        (SavedChange::Action(apply), SavedChange::Action(revert))
            if apply.key == revert.key
                && apply.key.environment == record.projection.environment =>
        {
            Some(record.status)
        }
        (SavedChange::Control(()), SavedChange::Control(()))
            if key.namespace == THREAD_OUTBOX_NAMESPACE =>
        {
            Some(record.status)
        }
        (SavedChange::Control(()), SavedChange::Control(()))
            if record.method == WsOrchestrationV2DispatchCommandRpc::TAG =>
        {
            // Old Stop and Resume stored unit changes, which also decode as empty send overlays.
            match serde_json::from_value(record.input).ok()? {
                OrchestrationV2Command::ThreadStop(_)
                | OrchestrationV2Command::SubagentStop(_)
                | OrchestrationV2Command::RunInterrupt(_)
                | OrchestrationV2Command::QueueResume(_) => Some(record.status),
                OrchestrationV2Command::ThreadPullRequestWatch(command) if !command.watching => {
                    Some(record.status)
                }
                OrchestrationV2Command::MessageDispatch(command)
                    if command
                        .manual_continuation_of_run_id
                        .as_ref()
                        .and_then(Option::as_ref)
                        .is_some() =>
                {
                    Some(record.status)
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Single-attempt actions are never sent again or applied as optimistic changes after a restart.
pub(crate) async fn recover_saved_actions(storage: &impl Storage, environment: &EnvironmentId) {
    let area = StorageArea::Ordinary;
    for namespace in [OUTBOX_NAMESPACE, THREAD_OUTBOX_NAMESPACE] {
        let Ok(keys) = storage.list(area, namespace.into()).await else {
            warn_outbox(
                module_path!(),
                "Could not list saved records for thread action outbox recovery",
            );
            continue;
        };
        for key in keys
            .into_iter()
            .filter(|key| key.environment.as_ref() == Some(environment))
        {
            let bytes = match storage.get(area, key.clone()).await {
                Ok(Some(bytes)) => bytes,
                Ok(None) => continue,
                Err(_) => {
                    warn_outbox(
                        module_path!(),
                        "Could not read a saved record for thread action outbox recovery",
                    );
                    continue;
                }
            };
            let Some(status) = saved_action_status(&key, &bytes) else {
                continue;
            };
            let terminal = matches!(
                status,
                CommandStatus::Accepted { .. }
                    | CommandStatus::AcceptedAwaitingEntity
                    | CommandStatus::Rejected(_)
            );
            // Another runtime can still dispatch a pending record or confirm an attempt.
            if !terminal && namespace == THREAD_OUTBOX_NAMESPACE {
                continue;
            }
            let mut transaction = StorageTransaction {
                conditions: vec![StorageCondition {
                    area,
                    key: key.clone(),
                    expected: Some(bytes.clone()),
                }],
                ordinary: vec![StorageWrite {
                    key: key.clone(),
                    value: None,
                }],
                secure: vec![],
            };
            if !terminal {
                let target = StorageKey {
                    namespace: THREAD_OUTBOX_NAMESPACE.into(),
                    ..key
                };
                transaction.conditions.push(StorageCondition {
                    area,
                    key: target.clone(),
                    expected: None,
                });
                transaction.ordinary.push(StorageWrite {
                    key: target,
                    value: Some(bytes),
                });
            }
            if !matches!(storage.transaction(transaction).await, Ok(true)) {
                warn_outbox(
                    module_path!(),
                    "Could not recover a saved thread action in the outbox",
                );
            }
        }
    }
}

struct Queue {
    queue: OperationQueue<Intent>,
    progress: RefCell<StoreProgress>,
}
struct ArchivedCacheEntry {
    session: u64,
    snapshot: Rc<OrchestrationV2ArchivedShellSnapshot>,
}

#[derive(Default)]
pub struct ActionState {
    queues: RefCell<BTreeMap<EnvironmentId, Rc<Queue>>>,
    archived: RefCell<BTreeMap<EnvironmentId, ArchivedCacheEntry>>,
    listeners: RefCell<Vec<futures::channel::mpsc::UnboundedSender<()>>>,
}
impl ActionState {
    pub(super) fn forget_environment(&self, environment: &EnvironmentId) {
        self.archived.borrow_mut().remove(environment);
        if let Some(queue) = self.queues.borrow_mut().remove(environment) {
            queue.queue.disconnect();
        }
    }
    pub(super) fn notify(&self) {
        self.listeners
            .borrow_mut()
            .retain(|s| s.unbounded_send(()).is_ok());
    }
    pub(super) fn changes(&self) -> LocalBoxStream<'static, ()> {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        self.listeners.borrow_mut().push(tx);
        rx.boxed_local()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ThreadActionMenu {
    pub items: Vec<t3_contracts::ipc::ContextMenuItemSchema>,
    pub unavailable_reason: Option<String>,
}
#[derive(Default)]
pub struct BatchReport {
    pub completed: Vec<ThreadKey>,
    pub failed: Vec<(ThreadKey, ClientError)>,
}

#[derive(Clone, Copy)]
enum MenuSurface {
    Header,
    Sidebar,
    Batch,
}

/// The visual order at the drop and the scoped client identities behind its row IDs.
pub struct SidebarDrop {
    pub items: Vec<crate::view_logic::shell::sidebar::ListItem>,
    pub threads: BTreeMap<String, ThreadKey>,
    pub source: String,
    pub destination: String,
    pub active_time_ordered: bool,
}

#[derive(Debug)]
pub struct SidebarDropFailure {
    pub title: &'static str,
    pub error: ClientError,
}

enum Confirmation {
    Preferences,
    Skip,
    ArchivePanel,
    SidebarBatch {
        targets: Rc<[BatchTarget]>,
        index: usize,
    },
}

struct BatchTarget {
    key: ThreadKey,
    binding: SessionBoundAction<ThreadKey>,
}

pub type ConfirmationPort =
    Rc<dyn Fn(String, bool) -> LocalBoxFuture<'static, Result<bool, ClientError>>>;

impl Intent {
    fn apply(
        &self,
        snapshot: &mut OrchestrationV2ShellSnapshot,
        status: &crate::operations::CommandStatus,
    ) {
        if let Action::Lifecycle(action) = &self.action {
            ThreadLifecycleIntent {
                thread: self.key.thread.clone(),
                action: action.clone(),
                now: self.now.clone(),
                now_epoch_ms: self.now_ms,
            }
            .apply(snapshot, status);
            return;
        }
        if matches!(self.action, Action::Archive) {
            if let Some(index) = snapshot
                .threads
                .iter()
                .position(|t| t.id == self.key.thread)
            {
                let mut row = snapshot.threads.remove(index);
                row.archived_at = Some(self.now.clone());
                snapshot.archived_threads.push(row);
            }
            return;
        }
        if matches!(self.action, Action::Unarchive) {
            if let Some(index) = snapshot
                .archived_threads
                .iter()
                .position(|t| t.id == self.key.thread)
            {
                let mut row = snapshot.archived_threads.remove(index);
                row.archived_at = None;
                snapshot.threads.push(row);
            }
            return;
        }
        if matches!(self.action, Action::Delete) {
            snapshot.threads.retain(|t| {
                t.id != self.key.thread && !super::deletion::is_side_chat_of(t, &self.key.thread)
            });
            snapshot.archived_threads.retain(|t| {
                t.id != self.key.thread && !super::deletion::is_side_chat_of(t, &self.key.thread)
            });
            return;
        }
        if let Some(row) = snapshot
            .threads
            .iter_mut()
            .chain(snapshot.archived_threads.iter_mut())
            .find(|t| t.id == self.key.thread)
        {
            match &self.action {
                Action::Rename(title) => row.title = title.clone(),
                Action::MarkRead => row.last_visited_at = Some(Some(self.now.clone())),
                Action::MarkUnread => row.last_visited_at = Some(None),
                _ => {}
            }
        }
    }
}

// Preserve typed guard/unsupported outcomes while the durable queue records delivery status.
struct RecordedEndpoint {
    endpoint: SessionEndpoint,
    failure: Rc<RefCell<Option<ClientError>>>,
    still_valid: Box<dyn Fn() -> bool>,
}
impl RpcEndpoint for RecordedEndpoint {
    fn destination(&self) -> Option<EnvironmentId> {
        self.endpoint.destination()
    }
    fn call<M: RpcMethod>(
        &self,
        input: M::Input,
    ) -> LocalBoxFuture<'_, Result<M::Output, ClientError>> {
        self.endpoint.call::<M>(input)
    }
    fn subscribe<M: RpcMethod>(
        &self,
        input: M::Input,
    ) -> LocalBoxStream<'static, Result<M::Output, ClientError>> {
        self.endpoint.subscribe::<M>(input)
    }
    fn command<M: RpcMethod>(
        &self,
        input: M::Input,
    ) -> LocalBoxFuture<'_, Result<M::Output, RpcCallError>>
    where
        M::Output: 'static,
    {
        if !(self.still_valid)() {
            *self.failure.borrow_mut() = Some(ClientError::SessionChanged);
            return futures::future::ready(Err(RpcCallError::NotSent(ClientError::SessionChanged)))
                .boxed_local();
        }
        let request = self.endpoint.command::<M>(input);
        async move {
            let result = request.await;
            *self.failure.borrow_mut() = match &result {
                Err(RpcCallError::NotSent(ClientError::Unsupported(reason))) => {
                    Some(ClientError::Unsupported(reason))
                }
                Err(RpcCallError::NotSent(ClientError::PermissionDenied { method })) => {
                    Some(ClientError::PermissionDenied {
                        method: method.clone(),
                    })
                }
                Err(RpcCallError::Interrupted) => Some(ClientError::Cancelled),
                Err(RpcCallError::Unknown) => Some(ClientError::DeliveryUnknown),
                _ => None,
            };
            result
        }
        .boxed_local()
    }
}

impl<P: Platform + Clone + 'static> ThreadOperations<P> {
    fn queue(&self, environment: &EnvironmentId) -> Rc<Queue> {
        let queue = self
            .state
            .actions
            .queues
            .borrow_mut()
            .entry(environment.clone())
            .or_insert_with(|| {
                Rc::new(Queue {
                    queue: OperationQueue::for_thread_actions(environment.clone()),
                    progress: RefCell::default(),
                })
            })
            .clone();
        queue
            .queue
            .observe_store(self.runtime.store(), &mut queue.progress.borrow_mut());
        queue
    }
    pub fn shell(&self, environment: &EnvironmentId) -> Option<Rc<OrchestrationV2ShellSnapshot>> {
        let base = self
            .runtime
            .store()
            .snapshot()
            .environments
            .get(environment)?
            .shell
            .snapshot
            .clone()?;
        Some(self.queue(environment).queue.view(
            &base,
            &ProjectionKey::shell(environment.clone()),
            |view, change, status| change.apply.apply(view, status),
        ))
    }
    pub fn archived_shell(
        &self,
        environment: &EnvironmentId,
    ) -> Option<Rc<OrchestrationV2ArchivedShellSnapshot>> {
        if let Some(lease) = self.runtime.mounted_archived_snapshot(environment) {
            return lease
                .resource()
                .settled_snapshot_for_session(self.runtime.automation_session(environment))
                .value;
        }
        let session = self.session_generation(environment)?;
        self.runtime.automation_session(environment)?;
        self.state
            .actions
            .archived
            .borrow()
            .get(environment)
            .filter(|entry| entry.session == session)
            .map(|entry| entry.snapshot.clone())
    }

    pub(super) async fn refresh_archived_shell(&self, environment: &EnvironmentId, sequence: u64) {
        if let Some(lease) = self.runtime.mounted_archived_snapshot(environment) {
            self.state.actions.archived.borrow_mut().remove(environment);
            lease.resource().invalidate();
            return;
        }
        const METHOD: &str = "orchestration.getArchivedShellSnapshot";
        if self.unsupported(environment, METHOD) {
            return;
        }
        let Ok(endpoint) = self.endpoint(environment) else {
            return;
        };
        let Some(session) = self.session_generation(environment) else {
            return;
        };
        self.state.actions.archived.borrow_mut().remove(environment);
        match endpoint
            .call::<WsOrchestrationV2GetArchivedShellSnapshotRpc>(Empty {})
            .await
        {
            Ok(shell)
                if Some(session) == self.session_generation(environment)
                    && shell.snapshot_sequence >= sequence =>
            {
                let mut entries = self.state.actions.archived.borrow_mut();
                if entries.get(environment).is_none_or(|prior| {
                    prior.session != session
                        || prior.snapshot.snapshot_sequence <= shell.snapshot_sequence
                }) {
                    entries.insert(
                        environment.clone(),
                        ArchivedCacheEntry {
                            session,
                            snapshot: Rc::new(shell),
                        },
                    );
                    drop(entries);
                    self.state.actions.notify();
                }
            }
            Err(error) => self.remember_unsupported(environment, METHOD, Some(session), &error),
            _ => {}
        }
    }

    pub fn thread_shell(&self, key: &ThreadKey) -> Option<Rc<OrchestrationV2ThreadShell>> {
        let shell = self.shell(&key.environment)?;
        shell
            .threads
            .iter()
            .chain(shell.archived_threads.iter())
            .find(|t| t.id == key.thread)
            .cloned()
            .map(Rc::new)
    }

    fn archived_thread_shell(&self, key: &ThreadKey) -> Option<Rc<OrchestrationV2ThreadShell>> {
        let lease = self.runtime.mounted_archived_snapshot(&key.environment)?;
        let archived = lease
            .resource()
            .settled_snapshot_for_session(self.runtime.automation_session(&key.environment))
            .value?;
        let store = self.runtime.store().snapshot();
        let state = &store.environments.get(&key.environment)?.shell;
        let shell = current_live_shell(state)?;
        if shell.snapshot_sequence >= archived.snapshot_sequence
            && shell.threads.iter().any(|row| row.id == key.thread)
        {
            return None;
        }
        archived
            .threads
            .iter()
            .find(|row| {
                row.id == key.thread && row.archived_at.is_some() && row.deleted_at.is_none()
            })
            .cloned()
            .map(Rc::new)
    }

    pub fn thread_action_menu(&self, key: &ThreadKey) -> ThreadActionMenu {
        self.action_menu(key, None, MenuSurface::Header)
    }

    pub fn sidebar_action_menu(
        &self,
        key: &ThreadKey,
        calendar: &crate::thread_views::shelves::SnoozeCalendar<'_>,
    ) -> ThreadActionMenu {
        self.action_menu(key, Some(calendar), MenuSurface::Sidebar)
    }

    fn action_menu(
        &self,
        key: &ThreadKey,
        calendar: Option<&crate::thread_views::shelves::SnoozeCalendar<'_>>,
        surface: MenuSurface,
    ) -> ThreadActionMenu {
        let Some(row) = self.thread_shell(key) else {
            return ThreadActionMenu {
                items: vec![],
                unavailable_reason: Some("This thread is no longer available.".into()),
            };
        };
        let snapshot = self.runtime.store().snapshot();
        let config = snapshot
            .environments
            .get(&key.environment)
            .and_then(|e| e.config.as_ref());
        let capabilities = config.map(|c| &c.environment.capabilities);
        let view = crate::services::models::present_thread_shell(
            key.environment.clone(),
            row.clone(),
            None,
        );
        let shelf =
            crate::view_logic::shell::sidebar::presentation::ThreadInput::from_environment_shell(
                &view,
                None,
                &crate::time::epoch_ms,
            )
            .shelf;
        let state = menu::MenuState {
            can_operate: self.can_operate(key),
            can_find: false,
            branch: row.branch.as_ref().map(|b| b.0.clone()),
            pinned: row.pinned_at.as_ref().is_some_and(Option::is_some),
            settled: row.settled_override == Some(AppThreadSettledOverride::Settled),
            auto_settle: row
                .auto_settle_disabled_at
                .as_ref()
                .is_none_or(Option::is_none),
            snoozed: !matches!(surface, MenuSurface::Batch)
                && crate::thread_views::shelves::effective_snoozed(
                    &shelf,
                    self.platform.now_epoch_ms() as i64,
                ),
            can_snooze: crate::thread_views::shelves::can_snooze(
                &shelf,
                self.platform.now_epoch_ms() as i64,
            ),
            running: !crate::services::models::thread_runtime_can_archive(view.runtime.as_ref()),
            settlement: capabilities.is_some_and(|c| c.thread_settlement == Some(true)),
            auto_settle_opt_out: capabilities
                .is_some_and(|c| c.thread_auto_settle_opt_out == Some(true)),
            snooze: capabilities.is_some_and(|c| c.thread_snooze == Some(true)),
            pinning: capabilities.is_some_and(|c| c.thread_pinning == Some(true)),
            title_regeneration: capabilities
                .is_some_and(|c| c.thread_title_regeneration == Some(true)),
            regenerating: row.title_regeneration.as_ref().is_some_and(Option::is_some),
            can_share: super::guest_share::can_share_with_guest(&self.runtime, key),
            presets: calendar.map_or_else(Vec::new, |calendar| {
                self.resolve_snooze_presets(&key.environment, calendar)
            }),
            ..Default::default()
        };
        let mut items = menu::build(&state);
        if matches!(surface, MenuSurface::Batch) && !state.can_snooze {
            items.retain(|item| item.id != "snooze");
        }
        for item in &mut items {
            if calendar.is_none()
                && item.id == "snooze"
                && let Some(children) = &mut item.children
            {
                for child in children {
                    child.disabled = Some(true);
                    child.detail = Some("This action is not available on this client yet.".into());
                }
            }
            if matches!(
                item.id.as_str(),
                "new-thread-on-branch" | "project-settings"
            ) {
                item.disabled = Some(true);
                item.detail = Some("This action is not available on this client yet.".into());
            }
            if row.archived_at.is_some() && item.id == "archive" {
                item.id = "unarchive".into();
                item.label = "Unarchive thread".into();
                item.disabled = Some(!state.can_operate);
            }
            if matches!(surface, MenuSurface::Header)
                && matches!(item.id.as_str(), "archive" | "unarchive" | "delete")
            {
                item.disabled = Some(true);
                item.detail = Some("Thread actions are not available on this client.".into());
            }
        }
        ThreadActionMenu {
            items,
            unavailable_reason: self
                .endpoint(&key.environment)
                .err()
                .map(|_| "This environment is not connected.".into()),
        }
    }
    pub fn sidebar_batch_menu(
        &self,
        keys: &[ThreadKey],
        calendar: &crate::thread_views::shelves::SnoozeCalendar<'_>,
    ) -> ThreadActionMenu {
        menu::build_batch(&self.sidebar_batch_menus(keys, Some(calendar)))
    }

    fn sidebar_batch_menus(
        &self,
        keys: &[ThreadKey],
        calendar: Option<&crate::thread_views::shelves::SnoozeCalendar<'_>>,
    ) -> Vec<(ThreadKey, ThreadActionMenu)> {
        keys.iter()
            .filter(|key| self.batch_mutation_is_current(key, false))
            .map(|key| {
                (
                    key.clone(),
                    self.action_menu(key, calendar, MenuSurface::Batch),
                )
            })
            .collect()
    }

    pub fn can_drag_thread(&self, key: &ThreadKey) -> bool {
        self.can_operate(key)
            && self
                .thread_shell(key)
                .is_some_and(|row| row.archived_at.is_none() && row.deleted_at.is_none())
            && self
                .runtime
                .store()
                .snapshot()
                .environments
                .get(&key.environment)
                .and_then(|env| env.config.as_ref())
                .is_some_and(|config| {
                    let caps = &config.environment.capabilities;
                    caps.thread_pinning == Some(true)
                        || caps.thread_pin_reorder == Some(true)
                        || caps.thread_settlement == Some(true)
                        || caps.thread_active_reorder == Some(true)
                })
    }

    fn sidebar_drop_plan(
        &self,
        drop: &SidebarDrop,
    ) -> Result<Vec<(ThreadKey, ThreadLifecycleAction)>, ClientError> {
        use crate::view_logic::shell::sidebar::{
            DropInput, DropPlan, ListItem, Section, plan_thread_drop, resolve_drop_target,
        };
        use ThreadLifecycleAction::*;
        use t3_contracts::base_schemas::TrimmedNonEmptyString;

        let Some(source) = drop.threads.get(&drop.source) else {
            return Ok(vec![]);
        };
        if !self.can_drag_thread(source) {
            return Ok(vec![]);
        }
        let Some(section) = drop.items.iter().find_map(|item| match item {
            ListItem::Thread { key, section } if key == &drop.source => Some(*section),
            _ => None,
        }) else {
            return Ok(vec![]);
        };
        let Some(target) = resolve_drop_target(&drop.items, &drop.source, &drop.destination) else {
            return Ok(vec![]);
        };
        let snapshot = self.runtime.store().snapshot();
        let caps = |key: &ThreadKey| {
            snapshot
                .environments
                .get(&key.environment)
                .and_then(|env| env.config.as_ref())
                .map(|config| &config.environment.capabilities)
        };
        let Some(source_caps) = caps(source) else {
            return Ok(vec![]);
        };
        if target.section == Section::Pinned
            && section != Section::Pinned
            && source_caps.thread_pinning != Some(true)
        {
            return Ok(vec![]);
        }
        // Snapshot each environment's projected shell once per hover or release.
        let shells = drop
            .threads
            .values()
            .map(|key| &key.environment)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter_map(|environment| self.shell(environment).map(|shell| (environment, shell)))
            .collect::<Vec<_>>();
        let rows = shells
            .iter()
            .flat_map(|(environment, shell)| {
                shell
                    .threads
                    .iter()
                    .filter(|row| row.archived_at.is_none() && row.deleted_at.is_none())
                    .map(|row| ((*environment, &row.id), row))
            })
            .collect::<BTreeMap<_, _>>();
        let Some(current) = rows.get(&(&source.environment, &source.thread)) else {
            return Ok(vec![]);
        };
        if drop
            .threads
            .get(&drop.destination)
            .is_some_and(|key| !rows.contains_key(&(&key.environment, &key.thread)))
        {
            return Ok(vec![]);
        }
        let mut pin_writable = BTreeSet::new();
        let mut active_writable = BTreeSet::new();
        let mut pin_keys = BTreeMap::new();
        let mut active_keys = BTreeMap::new();
        for (id, key) in &drop.threads {
            let Some(row) = rows.get(&(&key.environment, &key.thread)) else {
                continue;
            };
            pin_keys.insert(
                id.clone(),
                row.pin_order_key.clone().flatten().map(|key| key.0),
            );
            active_keys.insert(
                id.clone(),
                row.active_order_key.clone().flatten().map(|key| key.0),
            );
            if let Some(caps) = caps(key).filter(|_| self.can_operate(key)) {
                if caps.thread_pin_reorder == Some(true)
                    || (id == &drop.source && section != Section::Pinned)
                {
                    pin_writable.insert(id.clone());
                }
                if caps.thread_active_reorder == Some(true) {
                    active_writable.insert(id.clone());
                }
            }
        }
        let order = |section| {
            drop.items
                .iter()
                .filter_map(|item| match item {
                    ListItem::Thread {
                        key,
                        section: found,
                    } if *found == section => Some(key.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let plan = plan_thread_drop(DropInput {
            active_key: &drop.source,
            active_section: section,
            active_pinned: Some(current.pinned_at.as_ref().is_some_and(Option::is_some)),
            active_settled: Some(
                current.settled_override == Some(AppThreadSettledOverride::Settled),
            ),
            supports_settlement: source_caps.thread_settlement == Some(true),
            target: &target,
            pinned_order: &order(Section::Pinned),
            pinned_keys: &pin_keys,
            reorderable: Some(&pin_writable),
            active_order: &order(Section::Active),
            active_keys: &active_keys,
            active_reorderable: Some(&active_writable),
            active_time_ordered: drop.active_time_ordered,
        });
        let mut operations = vec![];
        let mut reorder = |assignments: Vec<(String, String)>, active: bool| {
            for (id, order_key) in assignments {
                if let Some(key) = drop.threads.get(&id) {
                    let order_key = TrimmedNonEmptyString(order_key);
                    operations.push((
                        key.clone(),
                        if active {
                            ReorderActive { order_key }
                        } else {
                            ReorderPin { order_key }
                        },
                    ));
                }
            }
        };
        match plan {
            DropPlan::None => return Ok(vec![]),
            DropPlan::Settle => operations.push((source.clone(), Settle)),
            DropPlan::ReorderPinned { assignments, .. } => reorder(assignments, false),
            DropPlan::Pin {
                order_key,
                extra_assignments,
                ..
            } => {
                // A new pin receives its key atomically with the lifecycle change.
                let pin = (
                    source.clone(),
                    Pin {
                        order_key: order_key.map(TrimmedNonEmptyString),
                    },
                );
                reorder(extra_assignments, false);
                operations.insert(0, pin);
            }
            DropPlan::MoveActive {
                assignments,
                unpin,
                unsettle,
                unsnooze,
                ..
            } => {
                reorder(assignments, true);
                let placement = [(unpin, Unpin), (unsettle, Unsettle), (unsnooze, Unsnooze)];
                operations.splice(
                    0..0,
                    placement
                        .into_iter()
                        .filter_map(|(apply, action)| apply.then(|| (source.clone(), action))),
                );
            }
        }
        // Refuse a known unavailable operation before changing any placement. Dispatch still
        // rechecks permissions and capabilities for each individual command.
        for (key, action) in &operations {
            let writable = self.can_operate(key)
                && caps(key).is_some_and(|caps| match action {
                    Pin { .. } | Unpin => caps.thread_pinning == Some(true),
                    ReorderPin { .. } => caps.thread_pin_reorder == Some(true),
                    ReorderActive { .. } => caps.thread_active_reorder == Some(true),
                    Settle | Unsettle => caps.thread_settlement == Some(true),
                    Unsnooze => caps.thread_snooze == Some(true),
                    _ => false,
                });
            if !writable {
                return Err(ClientError::PermissionDenied {
                    method: "orchestration.dispatchCommand".into(),
                });
            }
        }
        Ok(operations)
    }

    pub fn can_sidebar_drop(&self, drop: &SidebarDrop) -> bool {
        self.sidebar_drop_plan(drop)
            .is_ok_and(|operations| !operations.is_empty())
    }

    pub fn perform_sidebar_drop(
        &self,
        drop: SidebarDrop,
    ) -> LocalBoxFuture<'static, Result<bool, SidebarDropFailure>> {
        use ThreadLifecycleAction::*;
        let service = self.clone();
        async move {
            let operations =
                service
                    .sidebar_drop_plan(&drop)
                    .map_err(|error| SidebarDropFailure {
                        title: "Failed to move thread",
                        error,
                    })?;
            let settled = operations
                .iter()
                .any(|(_, action)| matches!(action, Settle));
            for (key, action) in operations {
                let title = match action {
                    Settle => "Failed to settle thread",
                    Unpin => "Failed to unpin thread",
                    Unsettle => "Failed to un-settle thread",
                    Unsnooze => "Failed to wake thread",
                    Pin { .. } => "Failed to pin thread",
                    ReorderPin { .. } => "Failed to reorder pinned threads",
                    ReorderActive { .. } => "Failed to reorder active threads",
                    _ => "Failed to move thread",
                };
                service
                    .dispatch_action(key, Action::Lifecycle(action), Confirmation::Skip, true)
                    .await
                    .map_err(|error| SidebarDropFailure { title, error })?;
            }
            Ok(settled)
        }
        .boxed_local()
    }

    fn bind_thread(&self, key: &ThreadKey) -> Result<SessionBoundAction<ThreadKey>, ClientError> {
        self.runtime.bind_action(&key.environment, key.clone())
    }

    fn bind_batch_targets(&self, keys: Vec<ThreadKey>) -> Result<Rc<[BatchTarget]>, ClientError> {
        if keys.is_empty() {
            return Err(ClientError::Cancelled);
        }
        keys.into_iter()
            .map(|key| {
                Ok(BatchTarget {
                    binding: self.bind_thread(&key)?,
                    key,
                })
            })
            .collect()
    }

    fn batch_targets_are_current(&self, targets: &[BatchTarget]) -> bool {
        targets.iter().all(|target| {
            target.binding.is_current(&self.runtime, &target.key)
                && self.batch_mutation_is_current(&target.key, false)
        })
    }

    fn batch_mutation_is_current(&self, key: &ThreadKey, needs_pin: bool) -> bool {
        self.thread_shell(key).is_some_and(|row| {
            row.archived_at.is_none()
                && row.deleted_at.is_none()
                && (!needs_pin || row.pinned_at.as_ref().is_some_and(Option::is_some))
        })
    }

    // The operation's own optimistic delete or unpin has already changed the projected row.
    fn server_thread_is_current(
        &self,
        key: &ThreadKey,
        archived_at: &Option<WireDateTime>,
    ) -> bool {
        let snapshot = self.runtime.store().snapshot();
        let Some(environment) = snapshot.environments.get(&key.environment) else {
            return false;
        };
        environment.shell.session == environment.session
            && environment.shell.snapshot.as_ref().is_some_and(|shell| {
                shell
                    .threads
                    .iter()
                    .chain(&shell.archived_threads)
                    .any(|row| {
                        row.id == key.thread
                            && &row.archived_at == archived_at
                            && row.deleted_at.is_none()
                    })
            })
    }

    pub fn snooze_after_choice(
        &self,
        keys: Vec<ThreadKey>,
        bulk: bool,
        choice: LocalBoxFuture<'static, Option<WireDateTime>>,
    ) -> LocalBoxFuture<'static, Result<BatchReport, ClientError>> {
        let service = self.clone();
        let targets = self.bind_batch_targets(keys);
        async move {
            let until = choice.await.ok_or(ClientError::Cancelled)?;
            let targets = targets?;
            if !bulk && targets.len() != 1 {
                return Err(ClientError::Cancelled);
            }
            if !service.batch_targets_are_current(&targets) {
                return Err(ClientError::SessionChanged);
            }
            if bulk {
                let keys = targets.iter().map(|target| target.key.clone()).collect();
                return service
                    .perform_sidebar_batch(keys, "snooze".into(), Some(until))
                    .await;
            }
            let target = &targets[0];
            service.snooze_thread(target.key.clone(), until).await?;
            Ok(BatchReport {
                completed: vec![target.key.clone()],
                ..Default::default()
            })
        }
        .boxed_local()
    }

    pub fn perform_sidebar_batch(
        &self,
        keys: Vec<ThreadKey>,
        id: String,
        until: Option<WireDateTime>,
    ) -> LocalBoxFuture<'static, Result<BatchReport, ClientError>> {
        use ThreadLifecycleAction::*;
        let service = self.clone();
        async move {
            let action = match id.as_str() {
                "unpin" => Action::Lifecycle(Unpin),
                "settle" => Action::Lifecycle(Settle),
                "snooze" => Action::Lifecycle(Snooze {
                    until: until.ok_or_else(|| Self::refused("Choose a snooze time."))?,
                }),
                "regenerate-title" => Action::RegenerateTitle,
                "mark-unread" => Action::MarkUnread,
                "delete" => Action::Delete,
                _ => return Err(ClientError::Unsupported("this batch action")),
            };
            let targets = menu::batch_targets(&service.sidebar_batch_menus(&keys, None), &id)?;
            let settings = service.runtime.composer_preferences().snapshot();
            let bound = service.bind_batch_targets(targets.clone())?;
            let count = targets.len();
            let confirmation = match id.as_str() {
                "delete" if settings.confirm_thread_delete => Some((
                    format!("Delete {count} {}?\nThis permanently clears conversation history for these threads.", if count == 1 { "thread" } else { "threads" }),
                    true,
                )),
                "unpin" if settings.confirm_thread_unpin => Some((
                    format!("Unpin {count} {}?\nThis will move the threads out of your pinned section.", if count == 1 { "thread" } else { "threads" }),
                    false,
                )),
                _ => None,
            };
            if let Some((message, destructive)) = confirmation {
                let confirm = service.state.confirmation.borrow().clone()
                    .ok_or(ClientError::Unsupported("thread action confirmation"))?;
                let answer = confirm(message, destructive).await;
                if !answer? {
                    return Err(ClientError::Cancelled);
                }
                if !service.batch_targets_are_current(&bound) {
                    return Err(ClientError::SessionChanged);
                }
                let current = menu::batch_targets(&service.sidebar_batch_menus(&targets, None), &id)?;
                if current != targets {
                    return Err(ClientError::SessionChanged);
                }
            }
            let mut report = BatchReport::default();
            for (index, target) in bound.iter().enumerate() {
                let key = &target.key;
                if !target.binding.is_current(&service.runtime, key) {
                    report.failed.push((key.clone(), ClientError::SessionChanged));
                    continue;
                }
                match menu::batch_targets(
                    &service.sidebar_batch_menus(std::slice::from_ref(key), None),
                    &id,
                ) {
                    Ok(keys) if keys.is_empty() => continue,
                    Err(error) => {
                        report.failed.push((key.clone(), error));
                        continue;
                    }
                    Ok(_) => {}
                }
                let confirmation = Confirmation::SidebarBatch { targets: bound.clone(), index };
                match service.dispatch_action(key.clone(), action.clone(), confirmation, true).await {
                    Ok(()) => report.completed.push(key.clone()),
                    Err(error) => {
                        let invalidated = matches!(error, ClientError::SessionChanged)
                            && !service.batch_targets_are_current(&bound[index..]);
                        report.failed.push((key.clone(), error));
                        if invalidated {
                            break;
                        }
                    }
                }
            }
            Ok(report)
        }.boxed_local()
    }

    fn command(
        &self,
        key: &ThreadKey,
        action: &Action,
    ) -> Result<OrchestrationV2Command, ClientError> {
        use ThreadLifecycleAction::*;
        let command_id = crate::operations::allocate_command_id(&self.platform, None)?;
        let (kind, fields) = match action {
            Action::Rename(title) => ("thread.metadata.update", json!({"title":title})),
            Action::RegenerateTitle => ("thread.metadata.update", json!({"regenerateTitle":true})),
            Action::CloseGuestShare => ("thread.guest-share.close", json!({})),
            Action::DismissGuestMessage(id) => {
                ("thread.guest-message.dismiss", json!({"guestMessageId":id}))
            }
            Action::SendGuestMessage(id) => (
                "message.dispatch",
                json!({
                    "messageId":command_id,
                    "guestMessageId":id,
                    "text":"",
                    "attachments":[],
                    "dispatchMode":{"type":"queue_after_active"},
                    "createdBy":"user",
                    "creationSource":self.runtime.creation_source(),
                }),
            ),
            Action::Archive => ("thread.archive", json!({})),
            Action::Unarchive => ("thread.unarchive", json!({})),
            Action::Delete => ("thread.delete", json!({})),
            Action::MarkRead => (
                "thread.visit",
                json!({"visitedAt":crate::time::iso_from_epoch_ms(self.platform.now_epoch_ms())}),
            ),
            Action::MarkUnread => ("thread.mark-unread", json!({})),
            Action::Lifecycle(action) => match action {
                Settle => ("thread.settle", json!({})),
                Unsettle => ("thread.unsettle", json!({"reason":"user"})),
                Snooze { until } => ("thread.snooze", json!({"snoozedUntil":until})),
                Unsnooze => ("thread.unsnooze", json!({"reason":"user"})),
                SetAutoSettle { enabled } => ("thread.auto-settle.set", json!({"enabled":enabled})),
                Pin { order_key } => (
                    "thread.pin",
                    order_key
                        .as_ref()
                        .map_or(json!({}), |k| json!({"orderKey":k})),
                ),
                Unpin => ("thread.unpin", json!({})),
                ReorderPin { order_key } => ("thread.pin.reorder", json!({"orderKey":order_key})),
                ReorderActive { order_key } => {
                    ("thread.active.reorder", json!({"orderKey":order_key}))
                }
                SetModel { selection } => (
                    "thread.model-selection.set",
                    json!({"modelSelection":selection}),
                ),
            },
        };
        let mut payload = json!({"type":kind,"commandId":command_id,"threadId":key.thread});
        if let Some(fields) = fields.as_object() {
            for (key, value) in fields {
                payload[key] = value.clone();
            }
        }
        serde_json::from_value(payload).map_err(Into::into)
    }
    pub fn perform(
        &self,
        key: ThreadKey,
        action: Action,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        self.perform_impl(key, action, true)
    }
    pub fn bind_confirmation(&self, port: ConfirmationPort) {
        *self.state.confirmation.borrow_mut() = Some(port);
    }
    pub(super) fn perform_impl(
        &self,
        key: ThreadKey,
        action: Action,
        notices: bool,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let confirmation = if notices {
            Confirmation::Preferences
        } else {
            Confirmation::Skip
        };
        self.dispatch_action(key, action, confirmation, notices)
    }

    fn dispatch_action(
        &self,
        key: ThreadKey,
        mut action: Action,
        confirmation: Confirmation,
        notices: bool,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let service = self.clone();
        let initial = match &confirmation {
            Confirmation::SidebarBatch { targets, index } => Ok(targets[*index].binding.clone()),
            _ => self.bind_thread(&key),
        };
        async move {
            let from_archive = matches!(confirmation, Confirmation::ArchivePanel);
            let batch = match &confirmation {
                Confirmation::SidebarBatch { targets, index } => Some(&targets[*index..]),
                _ => None,
            };
            let store = service.runtime.store();
            let bound = initial?;
            bound.check(&service.runtime, Some(&key))?;
            if batch.is_some()
                && !service.batch_mutation_is_current(&key, matches!(action, Action::Lifecycle(ThreadLifecycleAction::Unpin)))
            {
                return Err(ClientError::SessionChanged);
            }
            let session_is_current = || bound.is_current(&service.runtime, &key);
            let lookup_row = || {
                if from_archive {
                    service.archived_thread_shell(&key)
                } else {
                    service.thread_shell(&key)
                }
            };
            let mut row = lookup_row().ok_or_else(|| Self::refused("This thread is no longer available."))?;
            if service.unsupported(&key.environment, "orchestration.dispatchCommand") {
                return Err(ClientError::Unsupported("orchestration.dispatchCommand"));
            }
            if !matches!(action, Action::MarkRead | Action::MarkUnread) && !service.can_operate(&key) {
                return Err(ClientError::PermissionDenied { method: "orchestration.dispatchCommand".into() });
            }
            let mut confirmed = false;
            if matches!(confirmation, Confirmation::Preferences | Confirmation::ArchivePanel) {
                let settings = service.runtime.composer_preferences().snapshot();
                let request = match &action {
                    Action::Delete if settings.confirm_thread_delete => Some((format!("Delete thread \"{}\"?\nThis permanently clears conversation history for this thread.", row.title), true)),
                    Action::Archive if settings.confirm_thread_archive => Some((format!("Archive thread \"{}\"?", row.title), false)),
                    Action::Lifecycle(ThreadLifecycleAction::Unpin) if settings.confirm_thread_unpin => Some((format!("Unpin thread \"{}\"?\nThis will move the thread out of your pinned section.", row.title), false)),
                    _ => None,
                };
                if let Some((message, destructive)) = request {
                    let confirm = service.state.confirmation.borrow().clone()
                        .ok_or(ClientError::Unsupported("thread action confirmation"))?;
                    let answer = confirm(message, destructive).await;
                    if !answer? {
                        return Err(ClientError::Cancelled);
                    }
                    bound.check(&service.runtime, Some(&key))?;
                    row = lookup_row()
                        .filter(|current| current.archived_at == row.archived_at && current.deleted_at.is_none())
                        .ok_or(ClientError::SessionChanged)?;
                    confirmed = true;
                }
            }
            if let Action::Lifecycle(action) = &action {
                let snapshot = service.runtime.store().snapshot();
                let caps = snapshot.environments.get(&key.environment).and_then(|e| e.config.as_ref()).map(|c| &c.environment.capabilities);
                let supported = caps.is_some_and(|c| match action {
                    ThreadLifecycleAction::Settle | ThreadLifecycleAction::Unsettle => c.thread_settlement == Some(true),
                    ThreadLifecycleAction::Snooze { .. } | ThreadLifecycleAction::Unsnooze => c.thread_snooze == Some(true),
                    ThreadLifecycleAction::Pin { .. } | ThreadLifecycleAction::Unpin => c.thread_pinning == Some(true),
                    ThreadLifecycleAction::SetAutoSettle { .. } => c.thread_auto_settle_opt_out == Some(true),
                    ThreadLifecycleAction::ReorderPin { .. } => c.thread_pin_reorder == Some(true),
                    ThreadLifecycleAction::ReorderActive { .. } => c.thread_active_reorder == Some(true),
                    ThreadLifecycleAction::SetModel { .. } => true,
                });
                if !supported { return Err(ClientError::Unsupported("this thread action")); }
                if let ThreadLifecycleAction::Snooze { until } = action
                    && !crate::time::epoch_ms(&until.0).is_some_and(|wake| wake > service.platform.now_epoch_ms() as i64) {
                    return Err(Self::refused("That snooze time has passed. Choose another time."));
                }
            }
            if let Action::Rename(title) = &mut action {
                *title = t3_contracts::wire::trim_js(title).into();
                if title.is_empty() { return Err(Self::refused("Thread title cannot be empty")); }
                if title == &row.title { return Ok(()); }
            }
            if let Action::Lifecycle(ThreadLifecycleAction::Pin {order_key}) = &mut action
                && order_key.is_none() {
                let first = service.runtime.environments().iter().filter(|e|e.state.desired).filter_map(|e|service.shell(&e.id)).flat_map(|s|s.threads.clone()).filter(|t|t.pinned_at.as_ref().is_some_and(Option::is_some)).filter_map(|t|t.pin_order_key.flatten().map(|key|key.0)).min();
                *order_key=crate::thread_views::threads::sort::pin_order_key_between(None,first.as_deref()).map(t3_contracts::base_schemas::TrimmedNonEmptyString);
            }
            let menu = service.thread_action_menu(&key);
            if matches!(action,Action::Archive) && !crate::services::models::thread_runtime_can_archive(crate::services::models::present_thread_shell(key.environment.clone(),row.clone(),None).runtime.as_ref()) {
                return Err(Self::refused("Interrupt the current turn before changing this thread."));
            }
            let id = match &action { Action::Lifecycle(ThreadLifecycleAction::Snooze { .. }) => Some("snooze"), _ => None };
            if id.is_some_and(|id| menu.items.iter().any(|i| i.id == id && i.disabled == Some(true))) { return Err(Self::refused("Interrupt the current turn before changing this thread.")); }
            let command = service.command(&key, &action)?;
            let endpoint = bound.endpoint(&service.runtime, Some(&key))?;
            if !endpoint.available::<WsOrchestrationV2DispatchCommandRpc>(&command) { return Err(ClientError::PermissionDenied { method: "orchestration.dispatchCommand".into() }); }
            let session = service.session_generation(&key.environment);
            let deletion = if matches!(action, Action::Delete) {
                let thread_is_current = || {
                    session_is_current() && lookup_row().is_some_and(|current|
                        current.archived_at == row.archived_at && current.deleted_at.is_none()
                    )
                };
                let worktree_is_current = || {
                    thread_is_current()
                        && lookup_row().is_some_and(|current| {
                            current.worktree_path == row.worktree_path && current.project_id == row.project_id
                        })
                        && batch.is_none_or(|remaining| service.batch_targets_are_current(remaining))
                };
                let deletion = service.prepare_deletion(&key, &row, &endpoint, worktree_is_current).await?;
                if !thread_is_current() {
                    return Err(ClientError::SessionChanged);
                }
                if !service.can_operate(&key) {
                    return Err(ClientError::PermissionDenied { method: "orchestration.dispatchCommand".into() });
                }
                Some(deletion)
            } else {
                None
            };
            let generation = store.snapshot().environments.get(&key.environment)
                .map(|e| e.shell.generation).ok_or(ClientError::Disconnected)?;
            let undo = service.begin_thread_undo(&key, &action, &row, notices);
            let runtime = deletion.as_ref().map(|_| service.runtime.clone());
            let check_row = from_archive || confirmed || batch.is_some() || deletion.is_some()
                || matches!(action, Action::Lifecycle(ThreadLifecycleAction::Snooze { .. }));
            let still_valid: Box<dyn Fn() -> bool> = {
                let service = service.clone();
                let key = key.clone();
                let archived_at = row.archived_at.clone();
                let validate = move || {
                    bound.is_current(&service.runtime, &key)
                        && (!check_row || if from_archive {
                            service.archived_thread_shell(&key)
                                .is_some_and(|current| current.archived_at == archived_at)
                        } else {
                            service.server_thread_is_current(&key, &archived_at)
                        })
                };
                Box::new(validate)
            };
            let delivery = async move {
                let intent = Intent { key: key.clone(), action:action.clone(), now: WireDateTime(crate::time::iso_from_epoch_ms(service.platform.now_epoch_ms())), now_ms: service.platform.now_epoch_ms() };
                let queue = service.queue(&key.environment);
                let id = queue.queue.enqueue::<WsOrchestrationV2DispatchCommandRpc>(&service.platform, &command, ProjectionKey::shell(key.environment.clone()), generation,
                    ViewChange { apply: intent.clone(), revert: intent }).await.map_err(operation_error)?;
                service.state.actions.notify();
                let failure = Rc::new(RefCell::new(None));
                let recorded = RecordedEndpoint { endpoint: endpoint.clone(), failure: failure.clone(), still_valid };
                let result = queue.queue.dispatch(&service.platform, &recorded, &id).await;
                service.state.actions.notify();
                let report = result.map_err(operation_error)?;
                if let Some(error) = failure.borrow_mut().take() { service.remember_unsupported(&key.environment,"orchestration.dispatchCommand",session,&error); return Err(error); }
                match report.outcome {
                    CommandOutcome::Accepted { value, .. } => {
                        if let Some(deletion) = deletion {
                            service.accept_deletion(key, deletion, endpoint, value.sequence, report.persistence_error);
                            return Ok(());
                        }
                        if let Some(error) = report.persistence_error {
                            return Err(error);
                        }
                        service.commit_thread_undo(undo);
                        if matches!(action, Action::Archive | Action::Unarchive) {
                            let runtime = service.runtime.clone();
                            runtime.spawn(async move {
                                service.refresh_archived_shell(&key.environment, value.sequence).await;
                            }.boxed_local());
                        }
                        Ok(())
                    },
                    CommandOutcome::Rejected { reason } => Err(report.persistence_error.unwrap_or(ClientError::Rejected {message:reason,detail:None})),
                    CommandOutcome::NotSent => Err(ClientError::SessionChanged),
                    CommandOutcome::UnknownAfterDisconnect => Err(report.persistence_error.unwrap_or(ClientError::Disconnected)),
                }
            };
            if let Some(runtime) = runtime {
                // Once submitted, a delete belongs to the client even if the initiating row unmounts.
                let (reply, observer) = futures::channel::oneshot::channel();
                runtime.spawn(async move { let _ = reply.send(delivery.await); }.boxed_local());
                observer.await.map_err(|_| ClientError::Cancelled)?
            } else {
                delivery.await
            }
        }.boxed_local()
    }
    pub fn rename_thread(
        &self,
        key: ThreadKey,
        title: String,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        self.perform(key, Action::Rename(title))
    }
    pub fn archive_thread(
        &self,
        key: ThreadKey,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        self.perform(key, Action::Archive)
    }
    pub fn unarchive_thread(
        &self,
        key: ThreadKey,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        self.perform(key, Action::Unarchive)
    }
    pub fn delete_thread(
        &self,
        key: ThreadKey,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        self.perform(key, Action::Delete)
    }
    pub fn manage_archived_thread(
        &self,
        key: ThreadKey,
        delete: bool,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let action = if delete {
            Action::Delete
        } else {
            Action::Unarchive
        };
        self.dispatch_action(key, action, Confirmation::ArchivePanel, true)
    }

    pub fn settle_thread(
        &self,
        key: ThreadKey,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        self.perform(key, Action::Lifecycle(ThreadLifecycleAction::Settle))
    }
    pub fn unsettle_thread(
        &self,
        key: ThreadKey,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        self.perform(key, Action::Lifecycle(ThreadLifecycleAction::Unsettle))
    }
    pub fn snooze_thread(
        &self,
        key: ThreadKey,
        until: WireDateTime,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        self.perform(
            key,
            Action::Lifecycle(ThreadLifecycleAction::Snooze { until }),
        )
    }
    pub fn unsnooze_thread(
        &self,
        key: ThreadKey,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        self.perform(key, Action::Lifecycle(ThreadLifecycleAction::Unsnooze))
    }
    pub fn set_thread_pinned(
        &self,
        key: ThreadKey,
        pinned: bool,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        self.perform(
            key,
            Action::Lifecycle(if pinned {
                ThreadLifecycleAction::Pin { order_key: None }
            } else {
                ThreadLifecycleAction::Unpin
            }),
        )
    }
    pub fn mark_read(&self, key: ThreadKey) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        self.perform(key, Action::MarkRead)
    }
    pub fn mark_unread(&self, key: ThreadKey) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        self.perform(key, Action::MarkUnread)
    }
}
pub(super) fn operation_error(error: crate::operations::OperationError) -> ClientError {
    match error {
        crate::operations::OperationError::Client(error) => error,
        error => ClientError::InvalidPayload(error.to_string()),
    }
}

#[cfg(test)]
mod sidebar_drop_tests {
    use super::*;
    use crate::{
        ClientStore,
        composition::{ClientRuntime, Spawner},
        testing::environment::{EnvironmentPlatform, FakeEnvironment, shell},
        types::ThreadId,
        view_logic::shell::sidebar::{ListItem, Marker, Section},
    };
    use futures::{executor::LocalPool, task::LocalSpawnExt};

    fn key(id: &str) -> ThreadKey {
        ThreadKey {
            environment: EnvironmentId("sidebar-tests".into()),
            thread: ThreadId(id.into()),
        }
    }

    fn fixture(pool: &mut LocalPool) -> (ClientRuntime<EnvironmentPlatform>, FakeEnvironment) {
        let spawner = pool.spawner();
        let spawn: Spawner =
            Rc::new(move |task| spawner.spawn_local(task).expect("spawn test task"));
        let fake = FakeEnvironment::new("sidebar-tests", spawn.clone());
        let mut snapshot = shell(&[("first", "First"), ("second", "Second")]);
        for (index, row) in snapshot["threads"]
            .as_array_mut()
            .expect("test rows")
            .iter_mut()
            .enumerate()
        {
            row["pinnedAt"] = json!("2026-06-20T00:00:00Z");
            row["pinOrderKey"] = json!(["am", "bm"][index]);
        }
        fake.set_shell(snapshot);
        fake.edit_config(|config| {
            let capabilities = &mut config["environment"]["capabilities"];
            capabilities["threadPinning"] = json!(false);
            capabilities["threadPinReorder"] = json!(true);
            capabilities["threadSettlement"] = json!(false);
            capabilities["threadActiveReorder"] = json!(false);
        });
        let client = ClientRuntime::new(
            fake.platform(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        pool.run_until(client.pair(fake.pairing()))
            .expect("pair test server");
        pool.run_until_stalled();
        (client, fake)
    }

    fn pinned_drop() -> SidebarDrop {
        SidebarDrop {
            items: vec![
                ListItem::Marker(Marker::PinnedHeader),
                ListItem::Thread {
                    key: "first".into(),
                    section: Section::Pinned,
                },
                ListItem::Thread {
                    key: "second".into(),
                    section: Section::Pinned,
                },
                ListItem::Marker(Marker::PinnedDivider),
            ],
            threads: [
                ("first".into(), key("first")),
                ("second".into(), key("second")),
            ]
            .into(),
            source: "first".into(),
            destination: "second".into(),
            active_time_ordered: true,
        }
    }

    #[test]
    fn sidebar_drop_plans_a_pinned_reorder_with_only_reorder_permission() {
        let mut pool = LocalPool::new();
        let (client, _) = fixture(&mut pool);
        let service = client.thread_actions();
        let operations = service
            .sidebar_drop_plan(&pinned_drop())
            .expect("read live plan");
        assert!(
            matches!(operations.as_slice(), [(thread, ThreadLifecycleAction::ReorderPin { .. })] if thread == &key("first"))
        );
        let mut stale = pinned_drop();
        stale.threads.insert("second".into(), key("removed"));
        assert!(
            service
                .sidebar_drop_plan(&stale)
                .expect("read stale plan")
                .is_empty()
        );
    }

    #[test]
    fn can_drag_thread_checks_a_live_row_and_current_grants() {
        let mut pool = LocalPool::new();
        let (client, _) = fixture(&mut pool);
        let service = client.thread_actions();
        assert!(service.can_drag_thread(&key("first")));
        assert!(!service.can_drag_thread(&key("missing")));
        client
            .client(&key("first").environment)
            .and_then(|client| client.session())
            .expect("test session")
            .update_grants(crate::permissions::SessionGrants {
                scopes: ["orchestration:read".into()].into(),
                valid: true,
            });
        assert!(!service.can_drag_thread(&key("first")));
    }
}

#[cfg(test)]
mod delivery_tests {
    use super::*;
    use crate::{
        ClientStore,
        composition::{ClientRuntime, Spawner},
        operations::{StoredOperation, outbox_warnings::capture},
        persistence::Record,
        testing::environment::{EnvironmentPlatform, FakeEnvironment, projection, shell},
        thread_views::composer::send::SendService,
        types::ThreadId,
    };
    use futures::{executor::LocalPool, task::LocalSpawnExt};

    const DISPATCH: &str = "orchestration.dispatchCommand";

    struct RestartFixture {
        pool: LocalPool,
        server: FakeEnvironment,
        platform: EnvironmentPlatform,
        client: ClientRuntime<EnvironmentPlatform>,
        spawn: Spawner,
        environment: EnvironmentId,
    }

    impl RestartFixture {
        fn new() -> Self {
            let mut pool = LocalPool::new();
            let executor = pool.spawner();
            let spawn: Spawner =
                Rc::new(move |future| executor.spawn_local(future).expect("spawn test task"));
            let server = FakeEnvironment::new("outbox-restart", spawn.clone());
            server.set_shell(shell(&[("t1", "Original"), ("t2", "Second")]));
            let platform = server.platform();
            let client = ClientRuntime::new(
                platform.clone(),
                ClientStore::default(),
                OrchestrationV2CreationSource::Web,
                spawn.clone(),
            );
            let environment = pool.run_until(client.pair(server.pairing())).expect("pair");
            pool.run_until_stalled();
            Self {
                pool,
                server,
                platform,
                client,
                spawn,
                environment,
            }
        }

        fn key(&self, thread: &str) -> ThreadKey {
            ThreadKey {
                environment: self.environment.clone(),
                thread: ThreadId(thread.into()),
            }
        }

        fn rename(&mut self) -> Result<(), ClientError> {
            self.pool.run_until(
                self.client
                    .thread_actions()
                    .rename_thread(self.key("t1"), "Renamed".into()),
            )
        }

        fn restart(&mut self) {
            self.server.disconnect_sockets();
            self.client = ClientRuntime::new(
                self.platform.clone(),
                ClientStore::default(),
                OrchestrationV2CreationSource::Web,
                self.spawn.clone(),
            );
            self.pool.run_until(self.client.restore()).expect("restore");
            self.pool.run_until_stalled();
        }

        fn keys(&mut self, namespace: &str) -> Vec<StorageKey> {
            self.pool
                .run_until(self.platform.list(StorageArea::Ordinary, namespace.into()))
                .expect("list outbox")
        }

        fn stored(&mut self, key: &StorageKey) -> Option<Vec<u8>> {
            self.pool
                .run_until(self.platform.get(StorageArea::Ordinary, key.clone()))
                .expect("read outbox record")
        }

        fn write_records(&mut self, writes: Vec<StorageWrite>) {
            self.pool
                .run_until(self.platform.write(StorageArea::Ordinary, writes))
                .expect("write outbox fixture");
        }

        fn seed_legacy_control(&mut self, input: serde_json::Value) -> StorageKey {
            let key = self.key("t1");
            let queue = OperationQueue::new(self.environment.clone());
            let command = self
                .pool
                .run_until(queue.enqueue::<WsOrchestrationV2DispatchCommandRpc>(
                    &self.platform,
                    &serde_json::from_value(input).expect("valid control command"),
                    ProjectionKey::thread(key.environment, key.thread),
                    0,
                    ViewChange {
                        apply: (),
                        revert: (),
                    },
                ))
                .expect("persist with the old control queue");
            StorageKey::new(OUTBOX_NAMESPACE, Some(self.environment.clone()), &command.0)
        }

        fn seed_legacy_action(&mut self, id: &str, status: CommandStatus) -> StorageKey {
            let key = StorageKey::new(OUTBOX_NAMESPACE, Some(self.environment.clone()), id);
            let intent = Intent {
                key: self.key("t1"),
                action: Action::Rename("Earlier rename".into()),
                now: WireDateTime("2026-01-01T00:00:00.000Z".into()),
                now_ms: 0,
            };
            let record = Record {
                format_version: 1,
                kind: OUTBOX_NAMESPACE.into(),
                environment_id: key.environment.clone(),
                record_id: id.into(),
                payload_version: 1,
                payload: StoredOperation {
                    ordinal: 0,
                    command: crate::types::CommandId(id.into()),
                    projection: ProjectionKey::shell(self.environment.clone()),
                    generation: 0,
                    method: DISPATCH.into(),
                    input: json!({
                        "type": "thread.metadata.update",
                        "threadId": "t1",
                        "commandId": id,
                        "title": "Earlier rename",
                    }),
                    change: ViewChange {
                        apply: intent.clone(),
                        revert: intent,
                    },
                    status,
                },
            };
            self.pool
                .run_until(self.platform.write(
                    StorageArea::Ordinary,
                    vec![StorageWrite {
                        key: key.clone(),
                        value: Some(serde_json::to_vec(&record).expect("serialize legacy action")),
                    }],
                ))
                .expect("seed previous version's outbox");
            key
        }

        fn seed_pending_message(&mut self) -> StorageKey {
            let key = self.key("t2");
            let detached_composer = SendService::<_, SessionEndpoint>::new(
                self.environment.clone(),
                Rc::new(self.platform.clone()),
                self.client.store().clone(),
                OrchestrationV2CreationSource::Web,
            );
            self.pool
                .run_until(detached_composer.send_message(&key, "Still pending".into()))
                .expect("queue the message without connecting");
            let pending = detached_composer.pending_messages(&key);
            let [pending] = pending.as_slice() else {
                panic!("expected one pending message");
            };
            let message = &pending.message;
            let command = serde_json::from_value(json!({
                "type": "message.dispatch",
                "commandId": message.command_id,
                "threadId": key.thread,
                "messageId": message.message_id,
                "text": message.text,
                "attachments": [],
                "modelSelection": message.model_selection,
                "createdBy": "user",
                "creationSource": "web",
                "dispatchMode": {"type":"start_immediately"},
            }))
            .expect("build command");
            let queue = OperationQueue::new(self.environment.clone());
            self.pool
                .run_until(queue.enqueue::<WsOrchestrationV2DispatchCommandRpc>(
                    &self.platform,
                    &command,
                    ProjectionKey::thread(key.environment, key.thread),
                    0,
                    ViewChange {
                        apply: serde_json::to_value(message).expect("serialize pending message"),
                        revert: serde_json::Value::Null,
                    },
                ))
                .expect("persist the composer operation before dispatch");
            StorageKey::new(
                OUTBOX_NAMESPACE,
                Some(self.environment.clone()),
                &message.command_id.0,
            )
        }

        fn send(&mut self) {
            let before = self.server.calls(DISPATCH).len();
            self.pool
                .run_until(self.client.send_message(&self.key("t2"), "hello".into()))
                .expect("composer accepts a message");
            self.pool.run_until_stalled();
            let calls = self.server.calls(DISPATCH);
            let [message] = &calls[before..] else {
                panic!("expected one new dispatch, got {}", calls.len() - before);
            };
            assert_eq!(message["type"], "message.dispatch");
            assert_eq!(message["threadId"], "t2");
        }
    }

    #[test]
    fn composer_sends_after_restart_following_an_accepted_rename() {
        let mut fixture = RestartFixture::new();
        fixture.server.reply(DISPATCH, Ok(json!({"sequence": 2})));
        fixture.rename().expect("rename accepted");
        assert_eq!(
            fixture.server.calls(DISPATCH)[0]["type"],
            "thread.metadata.update"
        );
        fixture.send();
        fixture.restart();
        fixture.send();
    }

    #[test]
    fn mixed_legacy_outbox_recovers_actions_even_after_a_failed_move() {
        let mut fixture = RestartFixture::new();
        let legacy = fixture.seed_legacy_action("ambiguous", CommandStatus::UnknownDelivery);
        let bytes = fixture.stored(&legacy).expect("legacy bytes");
        let accepted =
            fixture.seed_legacy_action("received", CommandStatus::Accepted { sequence: 2 });
        fixture.seed_pending_message();
        fixture.platform.fake.fail_next_removal(OUTBOX_NAMESPACE);

        let ((), warnings) = capture(|| fixture.restart());
        assert_eq!(
            warnings,
            ["Could not recover a saved thread action in the outbox"]
        );
        assert_eq!(fixture.stored(&legacy), Some(bytes.clone()));
        assert_eq!(fixture.stored(&accepted), None);
        assert_eq!(fixture.server.calls(DISPATCH)[0]["text"], "Still pending");
        fixture.send();

        fixture.restart();
        assert_eq!(fixture.stored(&legacy), None);
        let destination = StorageKey {
            namespace: THREAD_OUTBOX_NAMESPACE.into(),
            ..legacy
        };
        assert_eq!(fixture.stored(&destination), Some(bytes));
        fixture.send();
    }

    #[test]
    fn pending_composer_operation_survives_legacy_migration() {
        let mut fixture = RestartFixture::new();
        let pending = fixture.seed_pending_message();
        let bytes = fixture.stored(&pending).expect("pending bytes");
        let legacy = fixture.seed_legacy_action("old-rename", CommandStatus::UnknownDelivery);
        let connects = fixture.server.defer_socket();

        fixture.restart();
        assert_eq!(fixture.stored(&legacy), None, "legacy actions migrated");
        assert_eq!(fixture.stored(&pending), Some(bytes));
        assert!(fixture.server.calls(DISPATCH).is_empty());

        connects.send(()).expect("release WebSocket handshake");
        fixture.pool.run_until_stalled();
        let calls = fixture.server.calls(DISPATCH);
        let [message] = calls.as_slice() else {
            panic!("expected exactly one pending dispatch, got {}", calls.len());
        };
        assert_eq!(message["commandId"], pending.record);
        assert_eq!(message["text"], "Still pending");
    }

    #[test]
    fn restart_prunes_rejected_and_accepted_actions_and_keeps_unresolved_actions() {
        let mut fixture = RestartFixture::new();
        let mut expected = Vec::new();
        for (id, status, keep) in [
            (
                "rejected",
                CommandStatus::Rejected("server refused".into()),
                false,
            ),
            ("accepted", CommandStatus::Accepted { sequence: 5 }, false),
            ("entity", CommandStatus::AcceptedAwaitingEntity, false),
            ("pending", CommandStatus::Pending, true),
            ("unknown", CommandStatus::UnknownDelivery, true),
        ] {
            let legacy = fixture.seed_legacy_action(id, status);
            let bytes = fixture.stored(&legacy).expect("original bytes");
            let destination = StorageKey {
                namespace: THREAD_OUTBOX_NAMESPACE.into(),
                ..legacy.clone()
            };
            fixture.write_records(vec![
                StorageWrite {
                    key: legacy,
                    value: None,
                },
                StorageWrite {
                    key: destination.clone(),
                    value: Some(bytes.clone()),
                },
            ]);
            expected.push((destination, keep.then_some(bytes)));
        }
        for _ in 0..2 {
            let ((), warnings) = capture(|| fixture.restart());
            assert!(warnings.is_empty(), "{warnings:?}");
            for (key, bytes) in &expected {
                let stored = fixture.stored(key);
                assert_eq!(
                    stored.is_some(),
                    bytes.is_some(),
                    "storage for {}",
                    key.record
                );
                assert_eq!(&stored, bytes);
            }
            assert!(fixture.server.calls(DISPATCH).is_empty());
        }
        fixture.send();
    }

    #[test]
    fn restart_moves_legacy_controls_only_once_and_preserves_composer_delivery() {
        let mut fixture = RestartFixture::new();
        let mut migrated = Vec::new();
        for input in [
            json!({"type":"thread.stop", "commandId":"stop", "threadId":"t1"}),
            json!({"type":"run.interrupt", "commandId":"interrupt", "threadId":"t1", "runId":"r"}),
            json!({"type":"subagent.stop", "commandId":"stop-child", "threadId":"t1", "runId":"r", "subagentId":"child"}),
            json!({"type":"thread.pull-request.watch", "commandId":"unwatch", "threadId":"t1",
                "host":"github.com", "repository":"owner/repo", "number":1, "watching":false}),
            json!({"type":"queue.resume", "commandId":"resume", "threadId":"t1"}),
            json!({"type":"message.dispatch", "commandId":"continue", "threadId":"t1",
                "messageId":"m", "text":"Continue where you left off.", "attachments":[],
                "createdBy":"user", "creationSource":"web", "dispatchMode":{"type":"start_immediately"},
                "manualContinuationOfRunId":"r"}),
        ] {
            let legacy = fixture.seed_legacy_control(input);
            let bytes = fixture.stored(&legacy).expect("legacy control");
            let target = StorageKey {
                namespace: THREAD_OUTBOX_NAMESPACE.into(),
                ..legacy.clone()
            };
            migrated.push((legacy, target, bytes));
        }
        // Overlay(None) serializes as null for both halves, exactly like legacy unit controls.
        let empty_overlay = fixture.seed_legacy_control(json!({
            "type":"message.dispatch", "commandId":"composer-empty", "threadId":"t1",
            "messageId":"m-empty", "text":"hello", "attachments":[],
            "createdBy":"user", "creationSource":"web", "dispatchMode":{"type":"start_immediately"}
        }));
        let overlay_bytes = fixture
            .stored(&empty_overlay)
            .expect("stored composer overlay");
        let pending = fixture.seed_pending_message();
        fixture.platform.fake.fail_next_removal(OUTBOX_NAMESPACE);
        fixture.restart();
        let (legacy, target, bytes) = migrated
            .iter()
            .min_by_key(|(legacy, _, _)| &legacy.record)
            .expect("first legacy control");
        assert_eq!(fixture.stored(legacy).as_ref(), Some(bytes));
        assert!(fixture.stored(target).is_none());
        let queue = OperationQueue::<serde_json::Value>::new(fixture.environment.clone());
        fixture
            .pool
            .run_until(queue.restore_available_skipping(&fixture.platform, is_legacy_thread_action))
            .expect("load through the composer filter");
        assert!(
            queue
                .status(&crate::types::CommandId(legacy.record.clone()))
                .is_none(),
            "a legacy control with a decodable overlay never enters the composer queue"
        );
        for _ in 0..2 {
            fixture.restart();
            assert_eq!(
                fixture.stored(&empty_overlay).as_ref(),
                Some(&overlay_bytes)
            );
            for (legacy, target, bytes) in &migrated {
                assert!(
                    fixture.stored(legacy).is_none(),
                    "{} was migrated",
                    legacy.record
                );
                assert_eq!(fixture.stored(target).as_ref(), Some(bytes));
            }
            let calls = fixture.server.calls(DISPATCH);
            assert_eq!(
                calls.len(),
                1,
                "only the pending composer dispatch may leave"
            );
            assert_eq!(calls[0]["commandId"], pending.record);
        }
        fixture.send();
    }

    #[test]
    fn recovery_preserves_a_pending_action_while_its_lane_is_busy() {
        let mut fixture = RestartFixture::new();
        let reply = fixture.server.defer_reply(DISPATCH);
        let actions = fixture.client.thread_actions();
        let key = fixture.key("t1");
        for title in ["First", "Second"] {
            let rename = actions.rename_thread(key.clone(), title.into());
            (fixture.spawn)(async move { rename.await.expect("rename succeeds") }.boxed_local());
            fixture.pool.run_until_stalled();
        }
        assert_eq!(fixture.server.calls(DISPATCH).len(), 1);
        let keys = fixture.keys(THREAD_OUTBOX_NAMESPACE);
        let pending = keys
            .into_iter()
            .find(|key| {
                let bytes = fixture.stored(key).expect("durable action");
                saved_action_status(key, &bytes) == Some(CommandStatus::Pending)
            })
            .expect("queued behind the first rename");

        fixture.pool.run_until(recover_saved_actions(
            &fixture.platform,
            &fixture.environment,
        ));
        assert!(fixture.stored(&pending).is_some());
        reply
            .send(Ok(json!({"sequence":2})))
            .expect("release first reply");
        fixture.pool.run_until_stalled();
        assert_eq!(fixture.server.calls(DISPATCH).len(), 2);
        assert!(
            fixture.stored(&pending).is_none(),
            "the second action eventually confirms"
        );
    }

    #[test]
    fn migration_does_not_resurrect_a_source_deleted_during_recovery() {
        let mut fixture = RestartFixture::new();
        let legacy = fixture.seed_legacy_action("removed", CommandStatus::UnknownDelivery);
        let bytes = fixture.stored(&legacy).expect("legacy action");
        let old_read = fixture.server.defer_read(legacy.clone());
        let platform = fixture.platform.clone();
        let environment = fixture.environment.clone();
        let recovery = async move { recover_saved_actions(&platform, &environment).await };
        (fixture.spawn)(recovery.boxed_local());
        fixture.pool.run_until_stalled();

        fixture.write_records(vec![StorageWrite {
            key: legacy.clone(),
            value: None,
        }]);
        old_read
            .send(Some(bytes))
            .expect("release the earlier read");
        fixture.pool.run_until_stalled();
        let target = StorageKey {
            namespace: THREAD_OUTBOX_NAMESPACE.into(),
            ..legacy
        };
        assert!(
            fixture.stored(&target).is_none(),
            "migration must respect concurrent deletion"
        );
    }

    #[test]
    fn migration_does_not_overwrite_an_existing_target() {
        let mut fixture = RestartFixture::new();
        let legacy = fixture.seed_legacy_action("collision", CommandStatus::UnknownDelivery);
        let bytes = fixture.stored(&legacy).expect("legacy action");
        let target = StorageKey {
            namespace: THREAD_OUTBOX_NAMESPACE.into(),
            ..legacy.clone()
        };
        let mut winner: Record<StoredOperation<Intent>> =
            serde_json::from_slice(&bytes).expect("valid action");
        winner.payload.status = CommandStatus::Pending;
        let winner = serde_json::to_vec(&winner).expect("serialize winning record");
        fixture.write_records(vec![StorageWrite {
            key: target.clone(),
            value: Some(winner.clone()),
        }]);
        fixture.restart();

        assert!(
            fixture.stored(&target).as_ref() == Some(&winner),
            "the destination won"
        );
        assert!(
            fixture.stored(&legacy).as_ref() == Some(&bytes),
            "a conflicting source stays intact"
        );
        assert!(fixture.server.calls(DISPATCH).is_empty());
    }

    #[test]
    fn stop_and_resume_attempts_use_the_thread_action_outbox() {
        let mut fixture = RestartFixture::new();
        fixture.server.edit_config(|config| {
            config["environment"]["capabilities"]["threadStop"] = json!(true);
        });
        fixture.restart();
        let key = fixture.key("t1");
        let mut thread = projection("t1", "Original", json!([]), json!([]));
        thread["runs"] = json!([{
            "id":"held", "threadId":"t1", "ordinal":1, "status":"queued", "queueHeld":true,
            "providerInstanceId":"codex", "modelSelection":{"instanceId":"codex","model":"gpt-5.4"},
            "providerThreadId":null, "userMessageId":"m", "rootNodeId":null, "activeAttemptId":null,
            "requestedAt":"2026-01-01T00:00:00Z", "startedAt":null, "completedAt":null,
            "checkpointId":null, "contextHandoffId":null
        }]);
        fixture.server.set_thread("t1", thread);
        fixture.client.open_thread(&key);
        fixture.pool.run_until_stalled();

        for (action, tag) in [
            (fixture.client.interrupt_thread(&key), "thread.stop"),
            (fixture.client.resume_thread(&key), "queue.resume"),
        ] {
            let reply = fixture.server.defer_reply(DISPATCH);
            let (send, receive) = futures::channel::oneshot::channel();
            (fixture.spawn)(
                async move {
                    send.send(action.await).expect("observe result");
                }
                .boxed_local(),
            );
            fixture.pool.run_until_stalled();
            assert_eq!(
                fixture
                    .server
                    .calls(DISPATCH)
                    .last()
                    .expect("action reached server")["type"],
                tag
            );
            assert!(
                fixture.keys(OUTBOX_NAMESPACE).is_empty(),
                "{tag} shared the composer queue"
            );
            let keys = fixture.keys(THREAD_OUTBOX_NAMESPACE);
            let [saved] = keys.as_slice() else {
                panic!("expected one fenced {tag} attempt");
            };
            let bytes = fixture.stored(saved).expect("durable attempt");
            assert_eq!(
                saved_action_status(saved, &bytes),
                Some(CommandStatus::UnknownDelivery)
            );

            // A second runtime attaching while the reply is held must leave the attempt intact.
            fixture.pool.run_until(recover_saved_actions(
                &fixture.platform,
                &fixture.environment,
            ));
            assert!(fixture.stored(saved).as_ref() == Some(&bytes));
            reply
                .send(Ok(json!({"sequence":2})))
                .expect("release reply");
            fixture
                .pool
                .run_until(receive)
                .expect("action completed")
                .expect("server accepted");
            assert!(
                fixture.stored(saved).is_none(),
                "the confirmed {tag} is pruned"
            );
        }
        fixture.restart();
        assert_eq!(
            fixture.server.calls(DISPATCH).len(),
            2,
            "actions never replay"
        );
        fixture.send();
    }

    #[test]
    fn accepted_thread_action_is_pruned_before_its_projection_catches_up() {
        let mut fixture = RestartFixture::new();
        fixture.server.reply(DISPATCH, Ok(json!({"sequence": 2})));
        fixture.rename().expect("rename accepted");
        assert!(fixture.keys(OUTBOX_NAMESPACE).is_empty());
        assert!(fixture.keys(THREAD_OUTBOX_NAMESPACE).is_empty());
        let row = fixture
            .client
            .thread_actions()
            .thread_shell(&fixture.key("t1"))
            .expect("thread");
        assert_eq!(row.title, "Renamed");
    }

    #[test]
    fn accepted_cleanup_failure_leaves_a_receipt_that_restart_prunes() {
        let mut fixture = RestartFixture::new();
        fixture
            .platform
            .fake
            .fail_next_removal(THREAD_OUTBOX_NAMESPACE);
        let (result, warnings) = capture(|| fixture.rename());
        result.expect("server accepted the rename");
        assert_eq!(
            warnings,
            ["Could not remove an accepted thread action from the outbox"]
        );
        let keys = fixture.keys(THREAD_OUTBOX_NAMESPACE);
        let [key] = keys.as_slice() else {
            panic!("expected one leftover accepted record");
        };
        let bytes = fixture.stored(key).expect("accepted record");
        let record = decode_stored_operation::<Intent>(key, &bytes).expect("valid action");
        assert!(matches!(record.status, CommandStatus::Accepted { .. }));

        fixture.restart();
        assert!(fixture.keys(THREAD_OUTBOX_NAMESPACE).is_empty());
        assert_eq!(fixture.server.calls(DISPATCH).len(), 1);
        fixture.send();
    }

    #[test]
    fn a_dispatched_action_with_a_lost_reply_is_never_replayed_on_restart() {
        let mut fixture = RestartFixture::new();
        let _held_reply = fixture.server.defer_reply(DISPATCH);
        let actions = fixture.client.thread_actions();
        let rename = actions.rename_thread(fixture.key("t1"), "Lost reply".into());
        (fixture.spawn)(rename.map(|_| ()).boxed_local());
        drop(actions);
        fixture.pool.run_until_stalled();
        assert_eq!(fixture.server.calls(DISPATCH).len(), 1);
        let keys = fixture.keys(THREAD_OUTBOX_NAMESPACE);
        let [key] = keys.as_slice() else {
            panic!("expected one fenced action");
        };
        let bytes = fixture.stored(key).expect("attempt fence");
        let record = decode_stored_operation::<Intent>(key, &bytes).expect("valid action");
        assert_eq!(record.status, CommandStatus::UnknownDelivery);
        let legacy = StorageKey {
            namespace: OUTBOX_NAMESPACE.into(),
            ..key.clone()
        };
        fixture
            .pool
            .run_until(fixture.platform.write(
                StorageArea::Ordinary,
                vec![
                    StorageWrite {
                        key: key.clone(),
                        value: None,
                    },
                    StorageWrite {
                        key: legacy.clone(),
                        value: Some(bytes.clone()),
                    },
                ],
            ))
            .expect("simulate the previous version's storage key");

        for _ in 0..2 {
            fixture.restart();
            assert_eq!(fixture.server.calls(DISPATCH).len(), 1);
            assert_eq!(fixture.stored(&legacy), None);
            assert_eq!(fixture.stored(key).as_ref(), Some(&bytes));
            let row = fixture
                .client
                .thread_actions()
                .thread_shell(&fixture.key("t1"))
                .expect("thread");
            assert_eq!(row.title, "Original");
        }
        fixture.send();
        fixture
            .pool
            .run_until(fixture.client.remove(&fixture.environment))
            .expect("forget environment");
        assert!(fixture.keys(THREAD_OUTBOX_NAMESPACE).is_empty());
    }

    fn check_unsent(action: Action, expected_command: &str, removal_fails: bool) {
        const OUTBOX: &str = THREAD_OUTBOX_NAMESPACE;
        let mut pool = LocalPool::new();
        let spawner = pool.spawner();
        let spawn: Spawner =
            Rc::new(move |task| spawner.spawn_local(task).expect("spawn test task"));
        let server = FakeEnvironment::new("thread-delivery", spawn.clone());
        server.set_shell(shell(&[("t1", "Original")]));
        server.edit_config(|config| {
            config["environment"]["capabilities"]["threadSettlement"] = json!(true);
        });
        let platform = server.platform();
        let client = ClientRuntime::new(
            platform.clone(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn.clone(),
        );
        let environment = pool.run_until(client.pair(server.pairing())).expect("pair");
        pool.run_until_stalled();

        let key = ThreadKey {
            environment: environment.clone(),
            thread: ThreadId("t1".into()),
        };
        let actions = client.thread_actions();
        actions.bind_confirmation(Rc::new(|_, _| async { Ok(true) }.boxed_local()));
        if removal_fails {
            platform.fake.fail_next_removal(OUTBOX);
        }

        server.disconnect_sockets();
        let result = pool.run_until(actions.perform(key.clone(), action.clone()));
        assert!(server.calls(DISPATCH).is_empty());
        let assert_original_row = |phase: &str| {
            let row = actions
                .thread_shell(&key)
                .expect("thread is still available");
            assert_eq!(row.title, "Original", "{action:?} {phase}");
            assert!(row.archived_at.is_none(), "{action:?} {phase}");
            assert_ne!(
                row.settled_override,
                Some(AppThreadSettledOverride::Settled),
                "{action:?} {phase}"
            );
        };
        assert_original_row("after disconnect");
        assert!(
            matches!(result, Err(ClientError::SessionChanged)),
            "{action:?}: {result:?}"
        );
        assert!(actions.queue(&environment).queue.records().is_empty());

        let records = pool
            .run_until(platform.list(StorageArea::Ordinary, OUTBOX.into()))
            .expect("list outbox");
        if removal_fails {
            let [record] = records.as_slice() else {
                panic!("expected the fenced record")
            };
            let saved = pool
                .run_until(platform.get(StorageArea::Ordinary, record.clone()))
                .expect("read fenced record")
                .expect("fence remains");
            let saved: crate::persistence::Record<crate::operations::StoredOperation<Intent>> =
                serde_json::from_slice(&saved).expect("operation record");
            assert!(matches!(saved.payload.status, CommandStatus::Rejected(_)));
        } else {
            assert!(records.is_empty());
        }

        pool.run_until(client.reconnect(&environment))
            .expect("reconnect");
        pool.run_until_stalled();
        assert_original_row("after reconnect");
        assert!(
            server.calls(DISPATCH).is_empty(),
            "reconnect must not replay an action"
        );
        let menu = actions.thread_action_menu(&key);
        assert!(menu.unavailable_reason.is_none());
        for (original, opposite) in [("archive", "unarchive"), ("settle", "unsettle")] {
            assert!(
                menu.items.iter().any(|item| item.id == original),
                "{action:?}: missing {original}"
            );
            assert!(
                !menu.items.iter().any(|item| item.id == opposite),
                "{action:?}: unexpected {opposite}"
            );
        }

        pool.run_until(actions.perform(key, action.clone()))
            .expect("retry succeeds");
        let calls = server.calls(DISPATCH);
        assert_eq!(calls.len(), 1, "{action:?}");
        assert_eq!(calls[0]["type"], expected_command);

        if removal_fails {
            drop(actions);
            drop(client);
            server.disconnect_sockets();
            let restarted = ClientRuntime::new(
                platform.clone(),
                ClientStore::default(),
                OrchestrationV2CreationSource::Web,
                spawn,
            );
            pool.run_until(restarted.restore()).expect("restart");
            pool.run_until_stalled();
            let remaining = pool
                .run_until(platform.list(StorageArea::Ordinary, OUTBOX.into()))
                .expect("list outbox after restart");
            assert!(
                remaining.is_empty(),
                "the proved non-send is pruned on recovery"
            );
            assert_eq!(
                server.calls(DISPATCH).len(),
                1,
                "recovery never replays the delete"
            );
        }
    }

    #[test]
    fn unsent_thread_rename_can_be_retried() {
        check_unsent(
            Action::Rename("Renamed".into()),
            "thread.metadata.update",
            false,
        );
    }

    #[test]
    fn unsent_thread_delete_can_be_retried() {
        check_unsent(Action::Delete, "thread.delete", false);
    }

    #[test]
    fn unsent_thread_archive_can_be_retried() {
        check_unsent(Action::Archive, "thread.archive", false);
    }

    #[test]
    fn unsent_thread_settle_can_be_retried() {
        check_unsent(
            Action::Lifecycle(ThreadLifecycleAction::Settle),
            "thread.settle",
            false,
        );
    }

    #[test]
    fn unsent_thread_action_rolls_back_and_logs_failed_storage_removal() {
        let ((), warnings) = capture(|| {
            check_unsent(Action::Delete, "thread.delete", true);
        });
        assert_eq!(
            warnings,
            ["Could not remove an unsent thread action from the outbox"]
        );
    }
}
