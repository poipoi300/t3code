//! GUEST-1: the guest page through the production app at desktop and phone widths, over a
//! scripted transport: join, read the live thread, send for approval, and revocation.
#![allow(clippy::unwrap_used)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use futures::{StreamExt, channel::mpsc, channel::oneshot, future::LocalBoxFuture};
use serde_json::{Value, json};
use t3_client::guest::transport::{
    GuestError, GuestFailure, GuestFuture, GuestStreamHandle, GuestTransport,
};
use t3_contracts::orchestration_v2::OrchestrationV2ThreadHistoryPage;
use t3_ui::screens::guest::install_transport_for;

use crate::support::{DESKTOP, PHONE, start_on_web};

const NOW: &str = "2026-06-20T00:00:00.000Z";

type Frames = mpsc::UnboundedSender<Value>;
type HistoryGate = oneshot::Sender<Result<OrchestrationV2ThreadHistoryPage, GuestError>>;
type CommandReceiverQueue =
    Arc<Mutex<VecDeque<Result<mpsc::UnboundedReceiver<Value>, GuestError>>>>;

#[derive(Clone, Default)]
struct Probe {
    calls: Arc<Mutex<Vec<String>>>,
    frames: Arc<Mutex<Option<Frames>>>,
    history_gates: Arc<Mutex<VecDeque<HistoryGate>>>,
    command_pending: CommandReceiverQueue,
    command_drops: Arc<Mutex<Vec<String>>>,
}

impl Probe {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    fn command_drops(&self) -> Vec<String> {
        self.command_drops.lock().unwrap().clone()
    }
    fn push(&self, frame: Value) {
        let frames = self.frames.lock().unwrap();
        frames
            .as_ref()
            .expect("the stream is open")
            .unbounded_send(frame)
            .unwrap();
    }
    fn queue_command_output(&self) -> Frames {
        let (tx, rx) = mpsc::unbounded();
        self.command_pending.lock().unwrap().push_back(Ok(rx));
        tx
    }
    fn queue_command_output_error(&self, error: GuestError) {
        self.command_pending.lock().unwrap().push_back(Err(error));
    }
    fn resolve_history(&self, reply: Result<OrchestrationV2ThreadHistoryPage, GuestError>) {
        let gate = self
            .history_gates
            .lock()
            .unwrap()
            .pop_front()
            .expect("pending history request");
        gate.send(reply).unwrap();
    }
}

struct Wire {
    probe: Probe,
    stream: std::cell::RefCell<Option<mpsc::UnboundedReceiver<Value>>>,
    session_ok: bool,
}

struct Frames_ {
    rx: mpsc::UnboundedReceiver<Value>,
    drop_record: Option<(Arc<Mutex<Vec<String>>>, String)>,
}

impl Drop for Frames_ {
    fn drop(&mut self) {
        if let Some((drops, tag)) = self.drop_record.take() {
            drops.lock().unwrap().push(tag);
        }
    }
}

impl GuestStreamHandle for Frames_ {
    fn next(&mut self) -> GuestFuture<'_, Option<Value>> {
        Box::pin(async move { Ok(self.rx.next().await) })
    }
}

impl GuestTransport for Wire {
    fn redeem(&self, _credential: &str, name: &str) -> GuestFuture<'_, ()> {
        self.probe
            .calls
            .lock()
            .unwrap()
            .push(format!("redeem {name}"));
        Box::pin(async { Ok(()) })
    }
    fn session(&self, share: &str) -> GuestFuture<'_, ()> {
        self.probe
            .calls
            .lock()
            .unwrap()
            .push(format!("session {share}"));
        let ok = self.session_ok;
        Box::pin(async move {
            if ok {
                Ok(())
            } else {
                Err(GuestError::Rejected {
                    status: 403,
                    reason: GuestFailure::Invalid,
                    message: String::new(),
                })
            }
        })
    }
    fn open_stream(&self, share: &str) -> GuestFuture<'_, Box<dyn GuestStreamHandle>> {
        self.probe
            .calls
            .lock()
            .unwrap()
            .push(format!("stream {share}"));
        let receiver = self.stream.borrow_mut().take();
        Box::pin(async move {
            match receiver {
                Some(rx) => Ok(Box::new(Frames_ {
                    rx,
                    drop_record: None,
                }) as Box<dyn GuestStreamHandle>),
                None => Err(GuestError::Network("one stream per page".into())),
            }
        })
    }
    fn history(
        &self,
        share: &str,
        cursor: &str,
    ) -> GuestFuture<'_, OrchestrationV2ThreadHistoryPage> {
        self.probe
            .calls
            .lock()
            .unwrap()
            .push(format!("history {share} {cursor}"));
        let (tx, rx) = oneshot::channel();
        self.probe.history_gates.lock().unwrap().push_back(tx);
        Box::pin(async move {
            rx.await
                .unwrap_or_else(|_| Err(GuestError::Network("history gate dropped".into())))
        })
    }
    fn command_output(
        &self,
        share: &str,
        item: &str,
    ) -> GuestFuture<'_, Box<dyn GuestStreamHandle>> {
        self.probe
            .calls
            .lock()
            .unwrap()
            .push(format!("command-output {share} {item}"));
        let next = self.probe.command_pending.lock().unwrap().pop_front();
        let drops = self.probe.command_drops.clone();
        let item_tag = item.to_owned();
        Box::pin(async move {
            match next {
                Some(Ok(rx)) => Ok(Box::new(Frames_ {
                    rx,
                    drop_record: Some((drops, item_tag)),
                }) as Box<dyn GuestStreamHandle>),
                Some(Err(err)) => Err(err),
                None => Err(GuestError::Rejected {
                    status: 403,
                    reason: GuestFailure::Unavailable,
                    message: "This item is not available.".into(),
                }),
            }
        })
    }
    fn submit(&self, share: &str, text: &str) -> GuestFuture<'_, ()> {
        self.probe
            .calls
            .lock()
            .unwrap()
            .push(format!("submit {share} {text}"));
        Box::pin(async { Ok(()) })
    }
    fn sleep(&self, _millis: u64) -> LocalBoxFuture<'_, ()> {
        Box::pin(std::future::pending())
    }
    fn resource_url(&self, path: &str) -> Option<String> {
        Some(format!("https://guest.example{path}"))
    }
}

fn install(share: &str, session_ok: bool) -> Probe {
    let probe = Probe::default();
    let seen = probe.clone();
    install_transport_for(
        share,
        Arc::new(move || {
            let (sender, receiver) = mpsc::unbounded();
            *seen.frames.lock().unwrap() = Some(sender);
            Rc_::new(Wire {
                probe: seen.clone(),
                stream: std::cell::RefCell::new(Some(receiver)),
                session_ok,
            })
        }),
    );
    probe
}

type Rc_ = std::rc::Rc<Wire>;

fn view_frame(pending: &[&str]) -> Value {
    let messages: Vec<Value> = pending
        .iter()
        .enumerate()
        .map(|(n, text)| json!({"id":format!("m{n}"),"text":text,"status":"pending","submittedAt":NOW}))
        .collect();
    json!({"type":"view","view":{"shareId":"x","title":"Shared plan","guestName":"Sam",
        "expiresAt":"2026-06-21T00:00:00.000Z","messages":messages,
        "model":{"driver":"codex","name":"GPT"}}})
}

fn thread(id: &str) -> Value {
    json!({"id":id,"projectId":"project","title":"Shared plan","providerInstanceId":"codex","modelSelection":{"instanceId":"codex","model":"gpt-5.4"},"runtimeMode":"full-access","interactionMode":"default","branch":null,"worktreePath":null,"activeProviderThreadId":null,"lineage":{"rootThreadId":id,"parentThreadId":null,"relationshipToParent":null},"forkedFrom":null,"createdBy":"user","creationSource":"web","createdAt":NOW,"updatedAt":NOW,"archivedAt":null,"settledOverride":null,"settledAt":null,"lastVisitedAt":null,"deletedAt":null})
}

fn snapshot(id: &str, text: &str) -> Value {
    let item = json!({"id":"a1","type":"assistant_message","threadId":id,"runId":null,"nodeId":null,
        "providerThreadId":null,"providerTurnId":null,"nativeItemRef":null,"parentItemId":null,
        "ordinal":1,"status":"completed","title":null,"startedAt":null,"completedAt":null,
        "updatedAt":NOW,"messageId":"msg-a1","phase":"final_answer","streaming":false,
        "text":text,"attachments":[]});
    json!({"type":"thread","item":{"kind":"snapshot","snapshotSequence":1,"projection":{
        "thread":thread(id),"runs":[],"attempts":[],"nodes":[],"subagents":[],
        "providerSessions":[],"providerThreads":[],"providerTurns":[],"runtimeRequests":[],
        "messages":[],"plans":[],"turnItems":[item],"checkpointScopes":[],"checkpoints":[],
        "contextHandoffs":[],"contextTransfers":[],"visibleTurnItems":[],"updatedAt":NOW}}})
}

fn stream_open(app: &mut nsh_testing::Headless, probe: &Probe) {
    let probe = probe.clone();
    app.wait_until(
        "the stream opening",
        std::time::Duration::from_secs(5),
        move |_| probe.calls().iter().any(|call| call.starts_with("stream")),
    )
    .expect("the page opens its stream");
}

fn join_and_read(window: (f32, f32), share: &str) {
    // No cookie yet: the check that precedes the form is refused.
    let probe = install(share, false);
    let mut app = start_on_web(
        window,
        &format!("https://guest.example/guest#{share}.signature"),
    );
    app.wait_for("Join a shared thread").expect("the name form");
    assert!(!app.screen().shows("Connect to T3 Code"));
    assert_eq!(
        app.browser().url(),
        Some(format!("https://guest.example/guest?share={share}").as_str()),
        "the invite left the address"
    );
    app.type_text("label:Your name", "Sam").expect("name");
    app.press("role:button[Join]").expect("join");
    stream_open(&mut app, &probe);
    assert_eq!(
        probe.calls()[..2],
        ["session ".to_owned() + share, "redeem Sam".into()]
    );
    probe.push(view_frame(&[]));
    probe.push(snapshot("thread:shared", "The plan has three steps."));
    app.wait_for("The plan has three steps.")
        .expect("the live thread");
    assert!(app.screen().shows("Shared plan"));
    assert!(!app.screen().shows("Connect to T3 Code"));

    app.type_text("label:Message", "Looks good")
        .expect("compose");
    app.press("role:button[Send]").expect("send");
    probe.push(view_frame(&["Looks good"]));
    app.wait_for("Waiting for approval").expect("pending row");
    assert!(
        probe
            .calls()
            .iter()
            .any(|call| call == &format!("submit {share} Looks good"))
    );

    probe.push(json!({"type":"ended"}));
    app.wait_for("This link has ended").expect("revoked");
    assert!(!app.screen().shows("The plan has three steps."));
}

/// A browser that already joined opens its spent link and goes straight back in.
fn spent_link(window: (f32, f32), share: &str) {
    let probe = install(share, true);
    let mut app = start_on_web(
        window,
        &format!("https://guest.example/guest#{share}.signature"),
    );
    stream_open(&mut app, &probe);
    probe.push(view_frame(&[]));
    probe.push(snapshot("thread:shared", "Still here."));
    app.wait_for("Still here.").expect("back in the thread");
    assert!(!app.screen().shows("Join a shared thread"));
    assert!(probe.calls().iter().all(|call| !call.starts_with("redeem")));
}

#[test]
fn a_spent_link_goes_straight_back_in_at_both_widths() {
    spent_link(DESKTOP, "guest_spent_desktop");
    spent_link(PHONE, "guest_spent_phone");
}

#[test]
fn join_read_send_and_revocation_on_desktop() {
    join_and_read(DESKTOP, "guest_desktop");
}

#[test]
fn join_read_send_and_revocation_on_phone() {
    join_and_read(PHONE, "guest_phone");
}

fn returning(window: (f32, f32), share: &str, ok: bool) {
    let probe = install(share, ok);
    let mut app = start_on_web(
        window,
        &format!("https://guest.example/guest?share={share}"),
    );
    if ok {
        stream_open(&mut app, &probe);
        probe.push(view_frame(&[]));
        probe.push(snapshot("thread:shared", "Welcome back."));
        app.wait_for("Welcome back.")
            .expect("returning guest reads");
        assert!(!app.screen().shows("Join a shared thread"));
    } else {
        app.wait_for("This link has ended or is not valid")
            .expect("invalid link");
    }
}

#[test]
fn returning_guest_on_desktop_and_phone() {
    returning(DESKTOP, "guest_return_d", true);
    returning(PHONE, "guest_return_p", true);
}

#[test]
fn a_refused_cookie_shows_the_invalid_link_notice_at_both_widths() {
    returning(DESKTOP, "guest_refused_d", false);
    returning(PHONE, "guest_refused_p", false);
}

fn assistant_row(thread_id: &str, id: &str, ordinal: u64, text: &str) -> Value {
    json!({
        "position": 0,
        "visibility": "local",
        "sourceThreadId": thread_id,
        "sourceItemId": id,
        "item": {
            "id": id,
            "type": "assistant_message",
            "threadId": thread_id,
            "runId": null,
            "nodeId": null,
            "providerThreadId": null,
            "providerTurnId": null,
            "nativeItemRef": null,
            "parentItemId": null,
            "ordinal": ordinal,
            "status": "completed",
            "title": null,
            "startedAt": null,
            "completedAt": null,
            "updatedAt": NOW,
            "messageId": format!("msg-{id}"),
            "phase": "final_answer",
            "streaming": false,
            "text": text,
            "attachments": []
        }
    })
}

fn command_row_with_status(
    thread_id: &str,
    id: &str,
    ordinal: u64,
    input: &str,
    status: &str,
    exit_code: Option<i64>,
) -> Value {
    json!({
        "position": 0,
        "visibility": "local",
        "sourceThreadId": thread_id,
        "sourceItemId": id,
        "item": {
            "id": id,
            "type": "command_execution",
            "threadId": thread_id,
            "runId": null,
            "nodeId": null,
            "providerThreadId": null,
            "providerTurnId": null,
            "nativeItemRef": null,
            "parentItemId": null,
            "ordinal": ordinal,
            "status": status,
            "title": null,
            "startedAt": null,
            "completedAt": null,
            "updatedAt": NOW,
            "input": input,
            "outputOmitted": true,
            "exitCode": exit_code
        }
    })
}

fn command_row(
    thread_id: &str,
    id: &str,
    ordinal: u64,
    input: &str,
    exit_code: Option<i64>,
) -> Value {
    command_row_with_status(thread_id, id, ordinal, input, "completed", exit_code)
}

fn history_paging(window: (f32, f32), share: &str) {
    let probe = install(share, true);
    let mut app = start_on_web(
        window,
        &format!("https://guest.example/guest?share={share}"),
    );
    stream_open(&mut app, &probe);
    probe.push(view_frame(&[]));
    probe.push(json!({
        "type": "thread",
        "item": {
            "kind": "snapshot",
            "snapshotSequence": 1,
            "historyCursor": "c1",
            "hasMoreHistory": true,
            "projection": {
                "thread": thread("thread:shared"),
                "runs": [], "attempts": [], "nodes": [], "subagents": [],
                "providerSessions": [], "providerThreads": [], "providerTurns": [],
                "runtimeRequests": [], "messages": [], "plans": [],
                "turnItems": [assistant_row("thread:shared", "a2", 2, "Latest turn")["item"]],
                "checkpointScopes": [], "checkpoints": [], "contextHandoffs": [],
                "contextTransfers": [],
                "visibleTurnItems": [assistant_row("thread:shared", "a2", 2, "Latest turn")],
                "updatedAt": NOW
            }
        }
    }));
    app.wait_for("Latest turn").expect("latest turn");
    app.wait_for("role:button[Load earlier turns]")
        .expect("load earlier button");

    app.press("role:button[Load earlier turns]")
        .expect("press load earlier");
    app.wait_for("Loading earlier turns…")
        .expect("loading indicator");

    probe.resolve_history(Err(GuestError::Network("offline".into())));
    app.wait_for("Could not reach the server.")
        .expect("failed history error");
    app.wait_for("Load earlier turns")
        .expect("button re-enabled after failure");

    app.press("role:button[Load earlier turns]")
        .expect("retry load earlier");
    app.wait_for("Loading earlier turns…")
        .expect("loading indicator on retry");
    let page: OrchestrationV2ThreadHistoryPage = serde_json::from_value(json!({
        "snapshotSequence": 1,
        "items": [assistant_row("thread:shared", "a1", 1, "Earlier turn")],
        "nextCursor": null,
        "hasMoreHistory": false
    }))
    .unwrap();
    probe.resolve_history(Ok(page));

    app.wait_for("Earlier turn").expect("earlier turn merged");
    assert!(app.screen().shows("Latest turn"));
    assert!(!app.screen().shows("Could not reach the server."));
    assert!(!app.screen().shows("Load earlier turns"));
}

#[test]
fn guest_history_paging_loading_failed_and_end_of_history_at_both_widths() {
    history_paging(DESKTOP, "guest_history_d");
    history_paging(PHONE, "guest_history_p");
}

fn command_rows(window: (f32, f32), share: &str) {
    let probe = install(share, true);
    let ok_tx = probe.queue_command_output();
    probe.queue_command_output_error(GuestError::Rejected {
        status: 403,
        reason: GuestFailure::Unavailable,
        message: "This item is not available.".into(),
    });
    let live_tx = probe.queue_command_output();
    let mut app = start_on_web(
        window,
        &format!("https://guest.example/guest?share={share}"),
    );
    stream_open(&mut app, &probe);
    probe.push(view_frame(&[]));
    probe.push(json!({
        "type": "thread",
        "item": {
            "kind": "snapshot",
            "snapshotSequence": 1,
            "projection": {
                "thread": thread("thread:shared"),
                "runs": [], "attempts": [], "nodes": [], "subagents": [],
                "providerSessions": [], "providerThreads": [], "providerTurns": [],
                "runtimeRequests": [], "messages": [], "plans": [],
                "turnItems": [
                    command_row("thread:shared", "cmd-1", 1, "vp run check:changed", Some(0))["item"],
                    command_row("thread:shared", "cmd-err", 2, "cargo test", Some(1))["item"],
                    command_row_with_status("thread:shared", "cmd-live", 3, "tail -f build.log", "running", None)["item"],
                    assistant_row("thread:shared", "a1", 4, "All checks pass.")["item"]
                ],
                "checkpointScopes": [], "checkpoints": [], "contextHandoffs": [],
                "contextTransfers": [],
                "visibleTurnItems": [
                    command_row("thread:shared", "cmd-1", 1, "vp run check:changed", Some(0)),
                    command_row("thread:shared", "cmd-err", 2, "cargo test", Some(1)),
                    command_row_with_status("thread:shared", "cmd-live", 3, "tail -f build.log", "running", None),
                    assistant_row("thread:shared", "a1", 4, "All checks pass.")
                ],
                "updatedAt": NOW
            }
        }
    }));
    app.wait_for("All checks pass.").expect("reply");
    app.wait_for("vp run check:changed").expect("command row");
    assert!(
        probe
            .calls()
            .iter()
            .all(|call| !call.starts_with("command-output")),
        "command output must not stream while collapsed"
    );

    app.press("role:button[vp run check:changed]")
        .expect("expand command");
    app.wait_for("Loading output…").expect("loading output");
    ok_tx
        .unbounded_send(
            json!({"kind":"replace","text":"checking...\n","truncated":false,"running":true}),
        )
        .unwrap();
    app.wait_for("checking...").expect("streaming output");
    ok_tx
        .unbounded_send(
            json!({"kind":"append","text":"4 files checked\n","truncated":false,"running":false}),
        )
        .unwrap();
    app.wait_for("text:/4 files checked/")
        .expect("settled output");
    app.wait_until(
        "settled stream handle dropped",
        std::time::Duration::from_secs(5),
        |_| probe.command_drops().iter().any(|tag| tag == "cmd-1"),
    )
    .expect("settled output drops stream handle");

    // Collapse hides the output again.
    app.press("role:button[vp run check:changed]")
        .expect("collapse command");
    app.wait_until(
        "collapsed output hides",
        std::time::Duration::from_secs(5),
        |screen| !screen.shows("text:/4 files checked/"),
    )
    .expect("collapsed");

    // Unavailable output and non-zero exit code surface on expand.
    app.press("role:button[cargo test]")
        .expect("expand failing command");
    app.wait_for("Output is no longer available.")
        .expect("error state");
    app.wait_for("exit 1").expect("non-zero exit code");

    // Expanding a still-running command keeps its SSE stream open until collapsed.
    app.press("role:button[tail -f build.log]")
        .expect("expand live command");
    live_tx
        .unbounded_send(
            json!({"kind":"replace","text":"building crate...\n","truncated":false,"running":true}),
        )
        .unwrap();
    app.wait_for("building crate...").expect("live output");
    assert!(
        !probe.command_drops().iter().any(|tag| tag == "cmd-live"),
        "running command stream stays open while expanded"
    );
    app.press("role:button[tail -f build.log]")
        .expect("collapse live command");
    app.wait_until(
        "collapsing live command drops lease and SSE handle",
        std::time::Duration::from_secs(5),
        |screen| {
            !screen.shows("building crate...")
                && probe.command_drops().iter().any(|tag| tag == "cmd-live")
        },
    )
    .expect("collapse releases running stream handle");
}

#[test]
fn guest_command_output_row_streams_only_when_expanded_at_both_widths() {
    command_rows(DESKTOP, "guest_cmd_d");
    command_rows(PHONE, "guest_cmd_p");
}

fn ending_with_buffered_command_output(window: (f32, f32), share: &str) {
    let probe = install(share, true);
    let live_tx = probe.queue_command_output();
    let mut app = start_on_web(
        window,
        &format!("https://guest.example/guest?share={share}"),
    );
    stream_open(&mut app, &probe);
    probe.push(view_frame(&[]));
    probe.push(json!({
        "type": "thread",
        "item": {
            "kind": "snapshot",
            "snapshotSequence": 1,
            "projection": {
                "thread": thread("thread:shared"),
                "runs": [], "attempts": [], "nodes": [], "subagents": [],
                "providerSessions": [], "providerThreads": [], "providerTurns": [],
                "runtimeRequests": [], "messages": [], "plans": [],
                "turnItems": [
                    command_row_with_status("thread:shared", "cmd-live", 1, "tail -f build.log", "running", None)["item"]
                ],
                "checkpointScopes": [], "checkpoints": [], "contextHandoffs": [],
                "contextTransfers": [],
                "visibleTurnItems": [
                    command_row_with_status("thread:shared", "cmd-live", 1, "tail -f build.log", "running", None)
                ],
                "updatedAt": NOW
            }
        }
    }));
    app.wait_for("tail -f build.log").expect("command row");

    app.press("role:button[tail -f build.log]")
        .expect("expand live command");
    live_tx
        .unbounded_send(
            json!({"kind":"replace","text":"step 1\n","truncated":false,"running":true}),
        )
        .unwrap();
    app.wait_for("step 1").expect("initial live output");

    // Buffer a command output frame in the same turn as share revocation: tearing down thread_view
    // disposes the per-row signal without panicking on a buffered pump write and drops the handle.
    live_tx
        .unbounded_send(json!({"kind":"append","text":"step 2\n","truncated":false,"running":true}))
        .unwrap();
    probe.push(json!({"type":"ended"}));
    app.wait_for("This link has ended").expect("ended notice");
    app.wait_until(
        "ending share drops expanded command stream handle",
        std::time::Duration::from_secs(5),
        |_| probe.command_drops().iter().any(|tag| tag == "cmd-live"),
    )
    .expect("Ended teardown drops expanded lease and SSE handle");
}

#[test]
fn ending_the_share_with_buffered_command_output_releases_and_does_not_panic() {
    ending_with_buffered_command_output(DESKTOP, "guest_end_cmd_d");
    ending_with_buffered_command_output(PHONE, "guest_end_cmd_p");
}

/// Thumbnails, file rows and reply images load from the share's own routes and open there; a
/// dismissed message keeps names only, and a reply's relative path loads nothing.
fn attachments_and_media(window: (f32, f32), share: &str) {
    let probe = install(share, true);
    let mut app = start_on_web(
        window,
        &format!("https://guest.example/guest?share={share}"),
    );
    stream_open(&mut app, &probe);
    let attachment = |kind: &str, id: &str, name: &str| json!({"type":kind,"id":id,"name":name,"mimeType":if kind == "image" {"image/png"} else {"text/plain"},"sizeBytes":2048});
    probe.push(json!({"type":"view","view":{"shareId":share,"title":"Shared plan","guestName":"Sam",
        "expiresAt":"2026-06-21T00:00:00.000Z","model":{"driver":"codex","name":"GPT"},
        "messages":[
            {"id":"waiting","text":"","status":"pending","submittedAt":NOW,
             "attachments":[attachment("file", "pending-1", "mine.txt")]},
            {"id":"declined","text":"Never mind","status":"dismissed","submittedAt":NOW,
             "attachments":[attachment("image", "gone-1", "old.png"), attachment("file", "gone-2", "old.txt")]},
        ]}}));
    // A user row is an assistant row's shape with a user message's fields.
    let mut asked = assistant_row("thread:shared", "u1", 1, "Here are the files");
    asked["item"]["type"] = json!("user_message");
    asked["item"]["createdBy"] = json!("user");
    asked["item"]["creationSource"] = json!("web");
    asked["item"]["inputIntent"] = json!("turn_start");
    asked["item"]["attachments"] = json!([
        attachment("image", "img-1", "shot.png"),
        attachment("file", "doc-1", "notes.txt"),
    ]);
    let reply = assistant_row(
        "thread:shared",
        "a1",
        2,
        // The harness never loads an image: an authored size gives one a box to press.
        "<img src=\"/work/my%20chart.png\" alt=\"the chart\" width=\"200\" height=\"100\">\n\n![plot](/work/plot.png)\n\n![remote](https://example.com/r.png)\n\n![relative](chart.png)",
    );
    probe.push(
        json!({"type":"thread","item":{"kind":"snapshot","snapshotSequence":1,"projection":{
        "thread":thread("thread:shared"),"runs":[],"attempts":[],"nodes":[],"subagents":[],
        "providerSessions":[],"providerThreads":[],"providerTurns":[],"runtimeRequests":[],
        "messages":[],"plans":[],"turnItems":[asked["item"], reply["item"]],"checkpointScopes":[],
        "checkpoints":[],"contextHandoffs":[],"contextTransfers":[],
        "visibleTurnItems":[asked, reply],"updatedAt":NOW}}}),
    );
    app.wait_for("Here are the files").expect("the transcript");
    let file =
        |id: &str| format!("https://guest.example/api/guest/attachment?share={share}&id={id}");

    for (link, url) in [
        ("role:link[Preview shot.png]", file("img-1")),
        ("role:link[notes.txt]", file("doc-1")),
        ("role:link[mine.txt]", file("pending-1")),
        (
            "role:imagebutton[the chart]",
            format!(
                "https://guest.example/api/guest/media?share={share}&path=%2Fwork%2Fmy+chart.png"
            ),
        ),
    ] {
        app.press(link).expect(link);
        assert_eq!(app.screen().opened_urls().last(), Some(&url), "{link}");
    }
    assert!(app.screen().shows("2 KB"));
    // A dismissed message's files were deleted: names, and nothing to open.
    assert!(app.screen().shows("old.png") && app.screen().shows("old.txt"));
    for link in ["role:link[Preview old.png]", "role:link[old.txt]"] {
        assert!(!app.screen().matches(link).expect(link), "{link}");
    }

    // A later row leaves the earlier rows' elements, and so their loaded images, in place.
    let thumbnail = app
        .screen()
        .id("role:link[Preview shot.png]")
        .expect("thumbnail");
    probe.push(
        json!({"type":"thread","item":{"kind":"event","sequence":2,"event":{
        "type":"turn-item.updated","id":"event-2","threadId":"thread:shared","occurredAt":NOW,
        "payload":assistant_row("thread:shared", "a2", 3, "One more thing")["item"]}}}),
    );
    app.wait_for("One more thing").expect("the later reply");
    assert_eq!(
        app.screen()
            .id("role:link[Preview shot.png]")
            .expect("thumbnail"),
        thumbnail
    );

    // Each image element loads the very address its link opens.
    assert!(!app.screen().shows("shot.png"));
    app.fail_images(&file("img-1"))
        .expect("the thumbnail fails");
    app.wait_for("shot.png")
        .expect("a failed thumbnail shows its name");
    app.fail_images(&format!(
        "https://guest.example/api/guest/media?share={share}&path=%2Fwork%2Fplot.png"
    ))
    .expect("the reply image fails");
    app.wait_for("text:/Image unavailable.*plot/")
        .expect("the reply image loads through the media route");

    probe.push(json!({"type":"ended"}));
    app.wait_for("This link has ended").expect("revoked");
    assert!(!app.screen().matches("role:link[notes.txt]").expect("gone"));
}

#[test]
fn guest_attachments_and_reply_images_load_from_the_share_at_both_widths() {
    attachments_and_media(DESKTOP, "guest_files_d");
    attachments_and_media(PHONE, "guest_files_p");
}

/// An image in a link is the link's (TypeScript's `MarkdownLinkContext`): a press goes where the
/// reply pointed it and never opens the image itself.
fn linked_images(window: (f32, f32), share: &str) {
    let probe = install(share, true);
    let mut app = start_on_web(
        window,
        &format!("https://guest.example/guest?share={share}"),
    );
    stream_open(&mut app, &probe);
    probe.push(view_frame(&[]));
    // Small enough to sit in a line of text without overlapping the next.
    let image = |name: &str| {
        format!("<img src=\"/work/{name}.png\" alt=\"{name}\" width=\"14\" height=\"14\">")
    };
    // `alone` is all its link holds, so the link wraps it; `beside` shares its link with text;
    // `filed` is in a link to a file on the owner's machine; `relative` is alone in a link that
    // leaves the scheme to the page, as `beside_relative` is with text.
    let reply = assistant_row(
        "thread:shared",
        "a1",
        1,
        &format!(
            "[{}](https://example.com/alone)\n\n[see {}](https://example.com/beside)\n\n\
             [![](/work/c.png){}](/work/notes.md)\n\n[{}](//example.com/relative)\n\n\
             [see {}](//example.com/beside_relative)\n\nEnd of reply",
            image("alone"),
            image("beside"),
            image("filed"),
            image("relative"),
            image("beside_relative"),
        ),
    );
    probe.push(
        json!({"type":"thread","item":{"kind":"snapshot","snapshotSequence":1,"projection":{
        "thread":thread("thread:shared"),"runs":[],"attempts":[],"nodes":[],"subagents":[],
        "providerSessions":[],"providerThreads":[],"providerTurns":[],"runtimeRequests":[],
        "messages":[],"plans":[],"turnItems":[reply["item"]],"checkpointScopes":[],
        "checkpoints":[],"contextHandoffs":[],"contextTransfers":[],
        "visibleTurnItems":[reply],"updatedAt":NOW}}}),
    );
    app.wait_for("End of reply").expect("the reply");
    for (selector, urls) in [
        ("role:link[alone]", vec!["https://example.com/alone"]),
        (
            "role:imagebutton[beside]",
            vec!["https://example.com/beside"],
        ),
        ("role:imagebutton[filed]", vec![]),
        ("role:link[relative]", vec!["https://example.com/relative"]),
        (
            "role:imagebutton[beside_relative]",
            vec!["https://example.com/beside_relative"],
        ),
    ] {
        let before = app.screen().opened_urls().len();
        app.press(selector).expect(selector);
        assert_eq!(app.screen().opened_urls()[before..], urls, "{selector}");
    }
    for name in ["alone", "beside", "filed", "relative", "beside_relative"] {
        let anchor = format!("role:link[Preview {name}]");
        assert!(
            !app.screen().matches(&anchor).expect("selector"),
            "{anchor}"
        );
    }
}

#[test]
fn an_image_in_a_reply_link_follows_the_link_at_both_widths() {
    linked_images(DESKTOP, "guest_linked_d");
    linked_images(PHONE, "guest_linked_p");
}

#[test]
fn hostile_assistant_replies_render_without_crashing_the_guest_page() {
    let share = "guest_hostile_md";
    let probe = install(share, true);
    let mut app = start_on_web(
        DESKTOP,
        &format!("https://guest.example/guest?share={share}"),
    );
    stream_open(&mut app, &probe);
    probe.push(view_frame(&[]));

    let deep = format!("{}<b>deep-end</b>", ">".repeat(40_000));
    let deep_html = format!(
        "{}<p>visible words</p>{}",
        "<div>".repeat(70),
        "</div>".repeat(70)
    );
    let wide_table = format!(
        "<table>\n<tr>{}</tr>\n{}</table>",
        "<td colspan=64>cell</td>".repeat(500),
        "<tr></tr>\n".repeat(1_500)
    );
    let one_big_gfm = format!(
        "{}|\n{}|\n{}",
        "|h".repeat(256),
        "|-".repeat(256),
        "x\n".repeat(63)
    );
    let five_big_gfm = (0..5)
        .map(|_| format!("{one_big_gfm}\n"))
        .collect::<String>();
    let rows = [
        assistant_row("thread:shared", "h1", 1, "a\n-|\n- <"),
        assistant_row("thread:shared", "h2", 2, "i\n-\n--\ne\n-"),
        assistant_row("thread:shared", "h3", 3, &deep),
        assistant_row("thread:shared", "h4", 4, "[x](u (- \n))"),
        assistant_row("thread:shared", "h5", 5, "![](a (a@.a\n))"),
        assistant_row("thread:shared", "h6", 6, "![](a (\na@.a))"),
        assistant_row("thread:shared", "h7", 7, "<![C&#;"),
        assistant_row("thread:shared", "h8", 8, "<![CDATA\u{5e3}aaa&;"),
        assistant_row("thread:shared", "h9", 9, &deep_html),
        assistant_row("thread:shared", "h10", 10, &wide_table),
        assistant_row("thread:shared", "h11", 11, &five_big_gfm),
        assistant_row("thread:shared", "h12", 12, "Guest still alive"),
    ];
    let turn_items: Vec<_> = rows.iter().map(|row| row["item"].clone()).collect();
    probe.push(json!({
        "type": "thread",
        "item": {
            "kind": "snapshot",
            "snapshotSequence": 1,
            "projection": {
                "thread": thread("thread:shared"),
                "runs": [],
                "attempts": [],
                "nodes": [],
                "subagents": [],
                "providerSessions": [],
                "providerThreads": [],
                "providerTurns": [],
                "runtimeRequests": [],
                "messages": [],
                "plans": [],
                "turnItems": turn_items,
                "checkpointScopes": [],
                "checkpoints": [],
                "contextHandoffs": [],
                "contextTransfers": [],
                "visibleTurnItems": rows,
                "updatedAt": NOW,
            }
        }
    }));
    app.wait_for("visible words")
        .expect("guest page keeps deep HTML text");
    app.wait_for("Guest still alive")
        .expect("guest page renders hostile replies without crashing");
}
