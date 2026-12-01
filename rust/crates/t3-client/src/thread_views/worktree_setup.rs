//! Port of apps/web/src/components/chat/useWorktreeSetup.ts for a server thread: the setup
//! snapshot a thread's timeline shows, its cancellation and its terminal.
//!
//! The snapshot follows `subscribeWorktreeSetup` while the thread's run is preparing or the
//! thread has a worktree. A settled snapshot can outlast that subscription or its tracker
//! entry until the timeline retires the card.
use crate::{
    ClientError,
    composition::ClientRuntime,
    platform::Platform,
    rpc::{RpcEndpoint, RpcMethod},
    services::sessions::{EnvironmentStream, SessionBoundAction},
    thread_views::{composer::send::SendState, timeline_events::resolved_id},
    types::{Generation, ThreadKey},
    view_logic::chat_view::{
        resolve_visible_worktree_setup, resolve_worktree_setup_progress,
        worktree_setup_agent_started,
    },
};
use futures::{
    FutureExt, StreamExt,
    channel::mpsc,
    future::{AbortHandle, LocalBoxFuture},
    stream::LocalBoxStream,
};
use std::rc::{Rc, Weak};
use t3_contracts::{
    orchestration_v2::{
        ConversationMessageRole, OrchestrationV2RunStatus, OrchestrationV2ShellThreadStatus,
        ThreadShellActivityRunStatus,
    },
    rpc::{WsSubscribeWorktreeSetupRpc, WsWorktreeSetupCancelRpc},
    worktree_setup::{
        WorktreeSetupCancelInput, WorktreeSetupPhase, WorktreeSetupSnapshot,
        WorktreeSetupSubscribeInput,
    },
};

/// What the timeline needs from `useWorktreeSetup`: the card's snapshot (as the
/// MessagesTimeline row input carries it) and whether the worktree is still being prepared.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WorktreeSetupView {
    pub snapshot: Option<Rc<WorktreeSetupSnapshot>>,
    /// The snapshot as `MessagesTimelineRowsInput::worktree_setup` takes it, encoded once.
    pub row_input: Option<serde_json::Value>,
    pub preparing: bool,
    pub handed_off: bool,
    cancellation: Option<SetupCancellation>,
}

impl WorktreeSetupView {
    /// A card displaying a snapshot that did not come from a live subscription.
    pub fn for_display(snapshot: Rc<WorktreeSetupSnapshot>) -> Self {
        Self {
            snapshot: Some(snapshot),
            ..Self::default()
        }
    }

    pub fn can_cancel(&self) -> bool {
        self.cancellation.is_some()
    }
}

#[derive(Clone, Debug)]
struct SetupCancellation {
    action: SessionBoundAction<ThreadKey>,
    // Each accepted tracker frame has its own identity. The wire can give successive
    // attempts the same timestamp and has no attempt ID for the cancel RPC.
    frame: Weak<()>,
}

impl PartialEq for SetupCancellation {
    fn eq(&self, other: &Self) -> bool {
        self.action == other.action && self.frame.ptr_eq(&other.frame)
    }
}

struct TrackedSetup {
    snapshot: Rc<WorktreeSetupSnapshot>,
    session: Generation,
    // A settled snapshot can outlast its tracker frame.
    frame: Option<Rc<()>>,
}

impl TrackedSetup {
    fn accepts(&self, session: Generation, next: &WorktreeSetupSnapshot) -> bool {
        // An evicted entry has no sequence to compare with the next attempt.
        if session != self.session || self.frame.is_none() {
            return true;
        }
        let current = self.snapshot.as_ref();
        // A new attempt can arrive without an intervening null frame.
        next != current
            && (next.sequence >= current.sequence
                || crate::time::epoch_ms(&next.started_at.0)
                    .zip(crate::time::epoch_ms(&current.started_at.0))
                    .is_some_and(|(next, current)| next > current))
    }

    fn retain_settled(held: &mut Option<Self>) {
        match held {
            Some(current) if current.snapshot.phase != WorktreeSetupPhase::Running => {
                current.frame = None;
            }
            _ => *held = None,
        }
    }
}

/// `Ended` marks a tracker subscription that finished cleanly; the recovering stream would
/// otherwise swallow that end and stay pending.
enum TrackerFrame {
    Snapshot(Option<Box<WorktreeSetupSnapshot>>),
    Ended,
}

type SetupFrame = (Generation, TrackerFrame);

/// The thread facts the web hook reads from its active thread and activity run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ThreadFacts {
    known: bool,
    has_worktree: bool,
    run_preparing: bool,
    turn_started: bool,
}

impl ThreadFacts {
    fn setup_enabled(self) -> bool {
        self.known && (self.run_preparing || self.has_worktree)
    }
}

#[derive(Clone)]
pub struct WorktreeSetup<P: Platform + Clone + 'static> {
    runtime: ClientRuntime<P>,
    platform: P,
}

struct Abort(AbortHandle);
impl Drop for Abort {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl<P: Platform + Clone + 'static> WorktreeSetup<P> {
    pub fn new(runtime: ClientRuntime<P>, platform: P) -> Self {
        Self { runtime, platform }
    }

    /// The thread's visible setup: the current value first, then every change. The
    /// subscription runs only while the stream is held and the thread needs it.
    pub fn watch(&self, key: ThreadKey) -> LocalBoxStream<'static, WorktreeSetupView> {
        let (sender, receiver) = mpsc::unbounded();
        let runtime = self.runtime.clone();
        let platform = self.platform.clone();
        let driver = async move {
            let store = runtime.store().clone();
            let changes = store.subscribe_environment(&key.environment).map(|_| ());
            let mut changes = futures::stream::select(changes, runtime.message_changes()).fuse();
            let mut frames: Option<LocalBoxStream<'_, Result<SetupFrame, ClientError>>> = None;
            let mut held: Option<TrackedSetup> = None;
            let mut sent: Option<WorktreeSetupView> = None;
            let mut was_preparing = false;
            let mut preparation_ended = false;
            // The session whose tracker subscription ended cleanly; that tracker can never
            // answer again. A reconnect installs a new tracker inside the same stream, so the
            // mark only applies to frames from the session that ended.
            let mut tracker_ended: Option<Generation> = None;
            loop {
                let facts = thread_facts(&runtime, &key);
                let enabled = facts.setup_enabled();
                if enabled {
                    preparation_ended = false;
                } else if was_preparing {
                    preparation_ended = true;
                }
                // Only a preparation that never reached a worktree waits for the tracker's
                // terminal frame; a removed worktree still clears at once.
                was_preparing = facts.run_preparing && !facts.has_worktree;
                if held.as_ref().is_some_and(|held| {
                    !facts.known
                        || !store.session_is_current(&key.environment, held.session)
                        || (!facts.has_worktree && held.snapshot.phase == WorktreeSetupPhase::Done)
                }) {
                    held = None;
                }
                // The shell can report that preparation ended before the tracker's terminal
                // frame arrives (the server commits the run update before it finishes the
                // tracker). Keep a live pre-handoff Running setup subscribed until the tracker
                // answers, or the Failed/Cancelled card would be lost with the subscription.
                let awaiting_terminal = preparation_ended
                    && frames.is_some()
                    && held.as_ref().is_some_and(|held| {
                        tracker_ended != Some(held.session)
                            && held.frame.is_some()
                            && held.snapshot.phase == WorktreeSetupPhase::Running
                            && !worktree_setup_agent_started(&held.snapshot)
                    });
                if !enabled && !awaiting_terminal {
                    TrackedSetup::retain_settled(&mut held);
                }
                if enabled && frames.is_none() {
                    tracker_ended = None;
                    let input = WorktreeSetupSubscribeInput {
                        thread_id: key.thread.clone(),
                    };
                    let sessions = runtime
                        .query_connections(&key.environment)
                        .map(|connection| connection.session)
                        .boxed_local();
                    frames = Some(
                        EnvironmentStream::recovering(
                            key.environment.clone(),
                            sessions,
                            &platform,
                            <WsSubscribeWorktreeSetupRpc as RpcMethod>::NAME,
                            move |session| {
                                let generation = session.identity.generation;
                                session
                                    .endpoint
                                    .subscribe::<WsSubscribeWorktreeSetupRpc>(input.clone())
                                    .map(move |frame| {
                                        frame.map(|snapshot| {
                                            (
                                                generation,
                                                TrackerFrame::Snapshot(snapshot.map(Box::new)),
                                            )
                                        })
                                    })
                                    .chain(futures::stream::once(futures::future::ready(Ok((
                                        generation,
                                        TrackerFrame::Ended,
                                    )))))
                                    .boxed_local()
                            },
                        )
                        .boxed_local(),
                    );
                } else if !enabled && frames.is_some() && !awaiting_terminal {
                    frames = None;
                }
                let (snapshot, preparing) = resolve_view(
                    &runtime,
                    &key,
                    facts,
                    held.as_ref().map(|held| &held.snapshot),
                );
                let cancellation = held
                    .as_ref()
                    .filter(|held| {
                        !awaiting_terminal
                            && snapshot.is_some()
                            && held.snapshot.phase == WorktreeSetupPhase::Running
                    })
                    .and_then(|held| {
                        let frame = held.frame.as_ref()?;
                        let action = runtime.bind_action(&key.environment, key.clone()).ok()?;
                        (action.generation() == held.session).then(|| SetupCancellation {
                            action,
                            frame: Rc::downgrade(frame),
                        })
                    });
                let handed_off = facts.turn_started
                    && snapshot
                        .as_deref()
                        .is_some_and(worktree_setup_agent_started);
                if sent.as_ref().is_none_or(|view| {
                    view.preparing != preparing
                        || view.snapshot != snapshot
                        || view.handed_off != handed_off
                        || view.cancellation != cancellation
                }) {
                    let view = WorktreeSetupView {
                        row_input: snapshot
                            .as_ref()
                            .and_then(|value| serde_json::to_value(value.as_ref()).ok()),
                        snapshot,
                        preparing,
                        handed_off,
                        cancellation,
                    };
                    if sender.unbounded_send(view.clone()).is_err() {
                        return;
                    }
                    sent = Some(view);
                }
                // Frames first: when a tracker frame and a shell change are ready together,
                // the frame must land before the shell change can retire the subscription.
                let frame = match frames.as_mut() {
                    Some(frames) => futures::select_biased! {
                        frame = frames.next().fuse() => Some(frame),
                        change = changes.next() => match change {
                            Some(_) => None,
                            None => return,
                        },
                    },
                    None => match changes.next().await {
                        Some(_) => None,
                        None => return,
                    },
                };
                match frame {
                    Some(Some(Ok((session, TrackerFrame::Snapshot(Some(next))))))
                        if store.session_is_current(&key.environment, session)
                            && next.thread_id == key.thread
                            && held
                                .as_ref()
                                .is_none_or(|current| current.accepts(session, &next)) =>
                    {
                        held = Some(TrackedSetup {
                            snapshot: Rc::new(*next),
                            session,
                            frame: Some(Rc::new(())),
                        });
                    }
                    Some(Some(Ok((session, TrackerFrame::Snapshot(None)))))
                        if store.session_is_current(&key.environment, session) =>
                    {
                        TrackedSetup::retain_settled(&mut held);
                    }
                    // A tracker that ended cleanly will never answer. Once preparation is over
                    // the next pass drops the Running card and the dead subscription, so a
                    // later worktree can subscribe again.
                    Some(Some(Ok((session, TrackerFrame::Ended))))
                        if store.session_is_current(&key.environment, session) =>
                    {
                        tracker_ended = Some(session);
                    }
                    Some(None) => frames = None,
                    _ => {}
                }
            }
        };
        let abort = Abort(self.runtime.spawn(driver.boxed_local()));
        receiver
            .map(move |view| {
                let _ = &abort;
                view
            })
            .boxed_local()
    }

    /// `useWorktreeSetup().cancel`: true when the server cancelled the running setup. Failures
    /// stay typed here; the web reports none of them (`reportFailure: false`).
    pub fn cancel(
        &self,
        key: &ThreadKey,
        view: &WorktreeSetupView,
    ) -> LocalBoxFuture<'static, Result<bool, ClientError>> {
        let cancellation = view.cancellation.clone();
        let runtime = self.runtime.clone();
        let key = key.clone();
        async move {
            let Some(cancellation) = cancellation else {
                return Ok(false);
            };
            if cancellation.frame.upgrade().is_none()
                || !thread_facts(&runtime, &key).setup_enabled()
            {
                return Ok(false);
            }
            let Ok(endpoint) = cancellation.action.endpoint(&runtime, Some(&key)) else {
                return Ok(false);
            };
            let input = WorktreeSetupCancelInput {
                thread_id: key.thread,
            };
            endpoint
                .command::<WsWorktreeSetupCancelRpc>(input)
                .await
                .map(|result| result.cancelled)
                .map_err(|error| error.into_client_error())
        }
        .boxed_local()
    }

    /// `openSetupTerminal`: offered only for the setup of the thread being shown (a failed
    /// bootstrap deletes other threads' terminals). Opens and activates the terminal tab.
    pub fn open_terminal(
        &self,
        key: &ThreadKey,
        setup: &WorktreeSetupSnapshot,
        terminal: &str,
    ) -> bool {
        if setup.thread_id != key.thread {
            return false;
        }
        self.runtime.terminals().ensure(key, terminal, true, true);
        true
    }
}

fn thread_facts<P: Platform + Clone + 'static>(
    runtime: &ClientRuntime<P>,
    key: &ThreadKey,
) -> ThreadFacts {
    let Some(shell) = runtime.store().shared_shell(&key.environment) else {
        return ThreadFacts::default();
    };
    let Some(thread) = shell.threads.iter().find(|thread| thread.id == key.thread) else {
        return ThreadFacts::default();
    };
    let activity = thread.activity_run_status.as_ref().and_then(Option::as_ref);
    ThreadFacts {
        known: true,
        has_worktree: thread.worktree_path.is_some(),
        run_preparing: activity
            .map(|status| *status == ThreadShellActivityRunStatus::Preparing)
            .unwrap_or(
                thread.latest_run_id.is_some()
                    && thread.status == OrchestrationV2ShellThreadStatus::Preparing,
            ),
        // The activity timestamp anchors the sidebar timer and can be requestedAt.
        turn_started: match activity {
            Some(ThreadShellActivityRunStatus::Running | ThreadShellActivityRunStatus::Waiting) => {
                true
            }
            Some(
                ThreadShellActivityRunStatus::Preparing | ThreadShellActivityRunStatus::Starting,
            ) => false,
            None => thread
                .latest_run_started_at
                .as_ref()
                .is_some_and(Option::is_some),
        },
    }
}

fn resolve_view<P: Platform + Clone + 'static>(
    runtime: &ClientRuntime<P>,
    key: &ThreadKey,
    facts: ThreadFacts,
    held: Option<&Rc<WorktreeSetupSnapshot>>,
) -> (Option<Rc<WorktreeSetupSnapshot>>, bool) {
    let run_status = facts
        .run_preparing
        .then_some(OrchestrationV2RunStatus::Preparing);
    let (live, preparing) = resolve_worktree_setup_progress(
        &key.thread,
        false,
        run_status.as_ref(),
        held.map(Rc::as_ref),
        None,
    );
    let follow_up_sent = live.is_some_and(|setup| setup.phase != WorktreeSetupPhase::Running)
        && user_messages_exceed_one(runtime, key);
    let snapshot = resolve_visible_worktree_setup(live, None, facts.turn_started, follow_up_sent)
        .and(held)
        .cloned();
    (snapshot, preparing)
}

fn user_messages_exceed_one<P: Platform + Clone + 'static>(
    runtime: &ClientRuntime<P>,
    key: &ThreadKey,
) -> bool {
    let thread = runtime.store().shared_thread(key);
    let mut users = thread
        .iter()
        .flat_map(|thread| thread.messages.iter())
        .filter(|message| message.role == ConversationMessageRole::User);
    let first = users.next();
    if users.next().is_some() {
        return true;
    }
    let missing = if first.is_some() { 1 } else { 2 };
    let first_id = first.and_then(|message| resolved_id(&message.id));
    runtime
        .pending_messages(key)
        .iter()
        .filter(|pending| !matches!(pending.state, SendState::Restored { .. }))
        .filter(|pending| first_id != Some(pending.message.message_id.0.as_str()))
        .nth(missing - 1)
        .is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn snapshot(phase: &str, sequence: u64) -> WorktreeSetupSnapshot {
        serde_json::from_value(json!({"threadId":"t1","phase":phase,"startedAt":"2026-10-26T12:00:00.000Z",
            "endedAt":null,"branch":"t3/feature","baseRef":"main","worktreePath":null,"setupScript":null,
            "stages":[{"id":"agent","status":"pending","startedAt":null,"endedAt":null,"percent":null,"detail":null,"tail":[]}],
            "error":null,"sequence":sequence}))
        .unwrap()
    }

    #[test]
    fn the_row_input_is_the_snapshot_wire_shape() {
        let value = serde_json::to_value(snapshot("running", 1)).unwrap();
        assert_eq!(value["phase"], "running");
        assert_eq!(value["setupScript"], serde_json::Value::Null);
        assert_eq!(value["stages"][0]["id"], "agent");
    }
}
