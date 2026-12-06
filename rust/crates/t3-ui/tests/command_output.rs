//! Command output through the work row and the environment's streaming RPC.

#![cfg(not(target_arch = "wasm32"))]

use std::rc::Rc;

use futures::FutureExt;
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::{Value, json};
use t3_client::composition::{ClientRuntime, Spawner};
use t3_client::testing::{CallKind, environment::FakeEnvironment};
use t3_client::thread_views::messages_timeline::MessagesTimelineRow;
use t3_client::types::{EnvironmentId, ThreadId, ThreadKey};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;
use t3_ui::runtime::{Rt, Shared, host::Choice};
use t3_ui::screens::thread::rows::work::{WorkRowContext, WorkRowState, work_timeline_row};
use t3_ui::state::nav::{Navigator, Route};

const STREAM: &str = "orchestration.subscribeCommandOutput";
const AT: &str = "2026-01-01T00:00:00Z";
const COMMAND: &str = "echo one\r\necho two";
/// Untrusted input: padding, a paste-end marker, a direction override, a lone CR and a CRLF.
const HOSTILE: &str = "  echo safe \u{202e}# evil\rhidden\nprintf '\x1b[201~'\r\nnext\x00\x7f\n\n";

fn command_row(exit: Option<i32>, command: &str) -> MessagesTimelineRow {
    let entry = Rc::new(serde_json::from_value(json!({
        "id":"command", "createdAt":AT, "runId":null, "label":"Run build", "tone":"tool",
        "command":"make build", "itemType":"command_execution",
        "toolLifecycleStatus":if exit.is_some() { "failed" } else { "inProgress" },
        "projectedItem":{
            "position":0, "visibility":"local", "sourceThreadId":"source", "sourceItemId":"item",
            "item":{
                "id":"projected", "threadId":"view", "runId":null, "nodeId":null,
                "providerThreadId":null, "providerTurnId":null, "nativeItemRef":null,
                "parentItemId":null, "ordinal":1, "title":null, "startedAt":null,
                "completedAt":null, "updatedAt":AT, "type":"command_execution",
                "status":if exit.is_some() { "failed" } else { "running" },
                "input":command, "output":null, "exitCode":exit
            }
        }
    })).expect("projected command"));
    use t3_client::thread_views::messages_timeline::MessagesTimelineRowContent;
    MessagesTimelineRow {
        id: "work".into(),
        created_at: Some(AT.into()),
        continues_work_log: None,
        content: MessagesTimelineRowContent::Work {
            grouped_entries: vec![entry],
            is_expanded_tool_group: true,
            display_label: None,
        },
    }
}

fn frame(kind: &str, text: &str, running: bool) -> Value {
    json!({"kind":kind,"text":text,"running":running,"truncated":false})
}

#[component]
fn CommandFixture() -> impl IntoElement {
    fixture_view(COMMAND)
}

#[component]
fn HostileFixture() -> impl IntoElement {
    fixture_view(HOSTILE)
}

fn fixture_view(command: &'static str) -> impl IntoElement {
    t3_ui::theme::install(&Default::default());
    let key = ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("view".into()),
    };
    provide_context(Navigator::new(Route::Thread(key.clone())));
    let owner = Owner::current();
    let spawner: Spawner = Rc::new(move |future| {
        owner.run(|| spawn(future));
    });
    let server = FakeEnvironment::new("env", spawner.clone());
    server.register(STREAM, CallKind::Stream);
    server.edit_config(|config| {
        config["environment"]["capabilities"]["commandOutputStreaming"] = json!(true)
    });
    let frames = server.stream_updates(STREAM);
    let reopened = server.stream_updates(STREAM);
    let store = t3_client::ClientStore::default();
    let client = ClientRuntime::new(
        server.platform(),
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let rt = Rt::new(store, Rc::new(client.clone()), Choice::Demo);
    provide_context(rt);
    let pairing = client.pair(server.pairing());
    spawner(
        async move {
            pairing.await.expect("pair the environment");
        }
        .boxed_local(),
    );
    let exit = signal(None);
    let row = computed(move || Some(Shared(Rc::new(command_row(exit.get(), command)))));
    let state = WorkRowState::default();
    let context = WorkRowContext::new(state);
    let controls = |label: &'static str, action: Box<dyn Fn()>| {
        nsh_base::button()
            .test_id(label)
            .on_press(action)
            .child(text(label))
    };
    view().w_full().h_full()
        .child(text(move || {
            rt.store.track_environments();
            if client.command_output_streaming(&key.environment) {
                "connected"
            } else {
                "connecting"
            }
        }))
        .child(controls("first", Box::new({
            let frames = frames.clone();
            move || frames.unbounded_send(frame("replace", "begin\n\x1b[31mred\x1b[0m \x1b]8;;https://example.test\x07label\x1b]8;;\x07 \u{202e}end\n12%", true)).expect("open stream")
        })))
        .child(controls("next", Box::new({
            let frames = frames.clone();
            move || frames.unbounded_send(frame("append", "\r100%\n", true)).expect("open stream")
        })))
        .child(controls("closed", Box::new(move || {
            assert!(frames.is_closed(), "collapsing the work row releases the RPC");
            assert_eq!(server.calls(STREAM), [json!({"threadId":"source","itemId":"item"})]);
        })))
        .child(controls("finish", Box::new(move || {
            let long_output = "line of long output\n".repeat(180) + "done\n";
            reopened.unbounded_send(frame("replace", &long_output, false)).expect("new stream");
            exit.set(Some(7));
        })))
        .child(work_timeline_row(row, context))
}

fn fixture(width: f32, height: f32) -> Headless {
    let mut sets = t3_ui::registries();
    let mut registry = Registry::new();
    registry.register::<CommandFixture>();
    sets.push(registry);
    Headless::start(EngineConfig {
        ui_sets: sets,
        viewport: size(px(width), px(height)),
        ..EngineConfig::new(Root::of::<CommandFixture>())
    })
    .expect("command fixture")
}

fn start_hostile() -> Headless {
    let mut sets = t3_ui::registries();
    let mut registry = Registry::new();
    registry.register::<HostileFixture>();
    sets.push(registry);
    Headless::start(EngineConfig {
        ui_sets: sets,
        viewport: size(px(1024.0), px(768.0)),
        ..EngineConfig::new(Root::of::<HostileFixture>())
    })
    .expect("hostile command fixture")
}

#[test]
fn copy_command_preserves_crlf_multiline_script() {
    let mut app = fixture(1024.0, 768.0);
    app.wait_for("connected").expect("paired and configured");
    app.press("id:work-entry-command").expect("expand command");
    app.press("role:button[Copy command]")
        .expect("copy command");
    assert_eq!(app.screen().clipboard(), Some(COMMAND));
    assert!(!app.screen().matches("text:/␍/").expect("selector"));
}

#[test]
fn copy_command_copies_what_the_header_shows_not_the_raw_input() {
    // `ShellCommandBlock`: `withVisibleControlCharacters(command.trim())`. A CRLF pair stays;
    // the paste-end marker, direction override, lone CR and trailing controls cannot reach the
    // clipboard raw.
    let shown =
        "echo safe \\u{202e}# evil\u{240d}hidden\nprintf '\u{241b}[201~'\r\nnext\u{2400}\u{2421}";
    let mut app = start_hostile();
    app.wait_for("connected").expect("paired and configured");
    app.press("id:work-entry-command").expect("expand command");
    app.press("role:button[Copy command]")
        .expect("copy command");
    assert_eq!(app.screen().clipboard(), Some(shown));
    let copied = app.screen().clipboard().expect("clipboard");
    assert!(!copied.contains('\u{1b}'));
    assert!(!copied.contains('\u{202e}'));
    assert!(!copied.ends_with('\n'));
    assert!(app.screen().matches("text:/printf/").expect("selector"));
}

#[test]
fn a_work_row_streams_copies_and_closes_command_output() {
    for (width, height) in [(1024.0, 768.0), (390.0, 844.0)] {
        let mut app = fixture(width, height);
        app.wait_for("connected").expect("paired and configured");
        app.press("id:work-entry-command").expect("expand command");
        app.wait_for("Loading output…")
            .expect("expanded row subscribes");
        app.press("id:first").expect("first frame");
        app.wait_for("text:/12%/").expect("live cursor line");
        app.wait_for("text:/red/").expect("SGR text");
        app.wait_for("text:/label/")
            .expect("OSC label as plain text");
        assert!(
            !app.screen()
                .matches("text:/example.test/")
                .expect("selector")
        );
        assert!(!app.screen().matches("role:link").expect("selector"));
        app.press("id:next").expect("append frame");
        app.wait_for("text:/100%/").expect("redrawn cursor line");
        assert!(!app.screen().matches("text:/12%/").expect("selector"));
        app.press("role:button[Copy output]")
            .expect("copy folded output");
        assert_eq!(
            app.screen().clipboard(),
            Some("begin\nred label \\u{202e}end\n100%\n")
        );
        app.press("id:work-entry-command").expect("close command");
        app.press("id:closed").expect("stream released");
        assert!(!app.screen().matches("text:/100%/").expect("selector"));
        app.press("id:work-entry-command").expect("reopen command");
        app.wait_for("Loading output…").expect("new lease");
        app.press("id:finish").expect("settle command");
        app.wait_for("text:/done/").expect("final frame");
        app.wait_for("exit 7")
            .expect("nonzero exit code from projection");
        let panel = app
            .screen()
            .layout_nodes()
            .into_iter()
            .find(|node| node.test_id.as_deref() == Some("command-output"))
            .expect("scroll panel");
        assert!(panel.bounds.size.height.0 <= 320.0);
        let content = panel
            .scroll
            .and_then(|scroll| scroll.content_size)
            .expect("scrollable long output");
        assert!(content.height > panel.bounds.size.height);
    }
}
