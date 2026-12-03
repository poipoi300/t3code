use std::{
    rc::Rc,
    sync::Mutex,
    time::{Duration, SystemTime},
};

use futures::channel::mpsc::UnboundedSender;
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::{Value, json};
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    services::terminal_sessions::LaunchLocation,
    testing::environment::{FakeEnvironment, TerminalStream, shell},
    types::{EnvironmentId, ThreadId, ThreadKey},
};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

use crate::{
    app::{app_tree, provide_client_services},
    runtime::{Rt, host::Choice, tasks::watch},
    screens::panel::{Action, workspace_panel_host},
    state::nav::{Navigator, Route},
};

static FIXTURE: Mutex<()> = Mutex::new(());
const NOW: &str = "2026-06-20T00:00:00.000Z";

fn thread(index: usize) -> ThreadKey {
    ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId(format!("t{index}")),
    }
}

type Outputs = Vec<UnboundedSender<Value>>;

#[derive(Clone, PartialEq, Props)]
struct FixtureProps {
    count: usize,
    shared_thread_id: bool,
}

#[component]
fn Fixture(props: FixtureProps) -> impl IntoElement {
    let count = props.count;
    let route_key = move |index| {
        if props.shared_thread_id && index == 1 {
            ThreadKey {
                environment: EnvironmentId("other".into()),
                ..thread(0)
            }
        } else {
            thread(index)
        }
    };
    let owner = Owner::current();
    let spawn_on_ui: Spawner = Rc::new(move |future| {
        owner.run(|| watch(future));
    });
    let server = FakeEnvironment::new("env", spawn_on_ui.clone());
    let other = props
        .shared_thread_id
        .then(|| FakeEnvironment::at_origin("other", "http://127.0.0.1:2992", spawn_on_ui.clone()));
    let keys: Vec<_> = (0..count).map(route_key).collect();
    let rows: Vec<_> = keys
        .iter()
        .filter(|key| key.environment.0 == "env")
        .map(|key| (key.thread.0.as_str(), key.thread.0.as_str()))
        .collect();
    server.set_shell(shell(&rows));
    let permissions = ["orchestration:read", "terminal:read", "terminal:operate"];
    server.set_permissions(&permissions);
    if let Some(other) = &other {
        other.set_shell(shell(&[("t0", "Other thread")]));
        other.set_permissions(&permissions);
    }
    let outputs: Outputs = keys
        .iter()
        .enumerate()
        .map(|(index, key)| {
            let source = if key.environment.0 == "env" {
                &server
            } else {
                other.as_ref().expect("second server")
            };
            let output = source.terminal_stream(TerminalStream::Attach);
            output.unbounded_send(json!({"type":"snapshot","snapshot":{
            "threadId":key.thread,"terminalId":"term-1","cwd":"/workspace/project",
            "worktreePath":null,"status":"running","pid":1,"history":format!("ready {index}\r\n"),
            "exitCode":null,"exitSignal":null,"label":"","updatedAt":NOW
        }})).expect("snapshot queued");
            output
        })
        .collect();
    let metadata = server.terminal_stream(TerminalStream::Metadata);
    metadata
        .unbounded_send(json!({"type":"snapshot","terminals":[]}))
        .expect("metadata queued");
    let platform = other.as_ref().map_or_else(
        || server.platform(),
        |other| server.platform().with_environment(other),
    );
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        platform,
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawn_on_ui,
    );
    let terminals = client.terminals();
    let pairing = client.pair(server.pairing());
    let pair_other = client.clone();
    let nav = stored(None::<Navigator>);
    let panel = stored(None::<crate::screens::panel::PanelHost>);
    let maximized = signal(false);
    let index = signal(0_usize);
    let outputs = stored(outputs);
    let check = signal(String::new());
    let calls_summary = signal(String::new());
    let resize_requests = server.clone();
    watch(async move {
        pairing.await.expect("fake paired");
        if let Some(other) = other {
            pair_other
                .pair(other.pairing())
                .await
                .expect("second environment paired");
        }
    });

    let close = terminals.clone();
    let script = terminals.clone();
    let grants = client.clone();
    let go = move |next| {
        assert!(next < count);
        index.set(next);
        nav.get()
            .expect("navigator")
            .open(Route::Thread(route_key(next)));
    };
    view().w_full().h_full()
        .child(view().flex_row()
            .child(nsh_base::button().child(text(SharedString::from("Next thread"))).on_press(move || {
                go(index.get_untracked() + 1);
            }))
            .child(nsh_base::button().child(text(SharedString::from("First thread"))).on_press(move || {
                go(0);
            }))
            .child(nsh_base::button().child(text(SharedString::from("Arm switch"))).on_press(move || {
                set_timeout(Duration::from_secs(5), move || go(1));
            }))
            .child(nsh_base::button().child(text(SharedString::from("Set script checkout"))).on_press(move || {
                script.place_script_terminal(&thread(0), "term-1", LaunchLocation {
                    cwd: "/workspace/script-worktree".into(),
                    worktree_path: Some("/workspace/script-worktree".into()),
                });
            }))
            .child(nsh_base::button().child(text(SharedString::from("Mark first thread deleted"))).on_press({
                let store = store.clone();
                move || {
                    let key = thread(0);
                    let session = store.snapshot().environments[&key.environment].session;
                    store.update_shell(&key.environment, session, |state| {
                        let snapshot = Rc::make_mut(state.snapshot.as_mut().expect("live shell"));
                        snapshot.threads.iter_mut().find(|row| row.id == key.thread).expect("thread row").deleted_at =
                            Some(t3_contracts::wire::WireDateTime(NOW.into()));
                        true
                    });
                }
            }))
            .child(nsh_base::button().child(text(SharedString::from("Read terminals only"))).on_press(move || {
                grants.client(&thread(0).environment).and_then(|client| client.session())
                    .expect("terminal session")
                    .update_grants(t3_client::permissions::SessionGrants {
                        valid: true,
                        scopes: ["orchestration:read", "terminal:read"].into_iter().map(str::to_owned).collect(),
                    });
                // Wake the mounted drawer and panel leases to observe the updated grant.
                grants.terminals().set_height(&thread(0), 281.0);
            }))
            .child(nsh_base::button().child(text(SharedString::from("List server terminals"))).on_press({
                let server = server.clone();
                move || {
                    for call in server.calls("terminal.open") {
                        metadata.unbounded_send(json!({"type":"upsert","terminal":{
                            "threadId":call["threadId"],"terminalId":call["terminalId"],
                            "cwd":"/workspace/project","worktreePath":null,"status":"running","pid":1,
                            "exitCode":null,"exitSignal":null,"label":"","updatedAt":NOW,"hasRunningSubprocess":false
                        }})).expect("metadata listening");
                    }
                }
            }))
        )
        .child(view().flex_row()
            .child(nsh_base::button().child(text(SharedString::from("Check streams"))).on_press(move || {
                let connected = outputs.with(|outputs| {
                    outputs.iter().enumerate().filter(|(_, stream)| !stream.is_closed())
                        .map(|(index, _)| index.to_string()).collect::<Vec<_>>().join(",")
                });
                let collapsed = resize_requests.calls("terminal.resize").iter()
                    .any(|size| size["cols"] == 1 || size["rows"] == 1);
                let calls = |method, key| resize_requests.calls(method).into_iter()
                    .filter_map(|call| call[key].as_str().map(str::to_owned)).collect::<Vec<_>>().join(",");
                let widths = calls("terminal.resize", "threadId");
                let writes = calls("terminal.write", "data");
                let opens = calls("terminal.open", "cwd");
                let attaches = calls("terminal.attach", "terminalId");
                let ids = terminals.ui_state(&thread(0)).terminal_ids.join(",");
                check.set(format!("Streams: {connected}; collapsed terminal: {collapsed}"));
                calls_summary.set(format!("Calls: resize=[{widths}] write=[{writes}] open=[{opens}] attach=[{attaches}] tabs=[{ids}]"));
            }))
            .child(nsh_base::button().child(text(SharedString::from("Query first terminal cursor"))).on_press(move || {
                outputs.with(|outputs| {
                    outputs[0].unbounded_send(json!({
                        "type":"output","threadId":"t0","terminalId":"term-1","data":"\u{1b}[6n"
                    })).expect("the first attachment is still listening");
                });
            }))
            .child(nsh_base::button().child(text(SharedString::from("Output to first"))).on_press(move || {
                outputs.with(|outputs| {
                    outputs[0].unbounded_send(json!({
                        "type":"output","threadId":"t0","terminalId":"term-1","data":"while hidden\r\n"
                    })).expect("the first attachment is still listening");
                });
            }))
            .child(nsh_base::button().child(text(SharedString::from("Close first drawer"))).on_press(move || {
                close.set_open(&thread(0), false);
            }))
            .child(nsh_base::button().child(text(SharedString::from("Archive first thread"))).on_press({
                let store = store.clone();
                move || {
                    let key = thread(0);
                    let session = store.snapshot().environments[&key.environment].session;
                    store.update_shell(&key.environment, session, |state| {
                        let snapshot = Rc::make_mut(state.snapshot.as_mut().expect("live shell"));
                        let index = snapshot.threads.iter().position(|row| row.id == key.thread).expect("thread exists");
                        let mut archived = snapshot.threads.remove(index);
                        archived.archived_at = Some(t3_contracts::wire::WireDateTime(NOW.into()));
                        snapshot.archived_threads.push(archived);
                        true
                    });
                }
            }))
            .child(
                nsh_base::button()
                    .child(text(SharedString::from("Resize panel to full width")))
                    .on_press(move || {
                        let next = !maximized.get_untracked();
                        maximized.set(next);
                        panel.get().expect("workspace panel").apply(&thread(index.get_untracked()), Action::Maximize(next));
                    }),
            )
            )
        .child(text(move || check.get()))
        .child(text(move || calls_summary.get()))
        .child(text(move || format!("Fixture thread {}", index.get())))
        .child(app_tree(Rt::new(store, Rc::new(client.clone()), Choice::Client), Route::Home, move || {
            nav.replace(use_context::<Navigator>());
            panel.replace(Some(workspace_panel_host()));
            provide_client_services(&client);
        }))
}

fn start(count: usize) -> Headless {
    start_fixture(count, false, false)
}

fn start_fixture(count: usize, phone: bool, shared_thread_id: bool) -> Headless {
    let mut app = Headless::start(EngineConfig {
        ui_sets: crate::registries(),
        viewport: if phone {
            size(px(390.0), px(844.0))
        } else {
            size(px(1440.0), px(900.0))
        },
        clock: nsh_engine::Clock::manual(SystemTime::UNIX_EPOCH),
        environment: if phone {
            Default::default()
        } else {
            nsh_core::platform::Environment {
                os: nsh_core::platform::Os::Linux,
                idiom: nsh_core::platform::Idiom::Desktop,
                ..Default::default()
            }
        },
        ..EngineConfig::new(Root::new::<Fixture>(move || FixtureProps {
            count,
            shared_thread_id,
        }))
    })
    .expect("terminal workspace");
    app.wait_for("text:t0").expect("first thread listed");
    if shared_thread_id {
        app.wait_for("text:Other thread")
            .expect("second environment listed");
    }
    press(&mut app, "First thread");
    app
}

fn open(app: &mut Headless, index: usize) {
    app.press("role:button[Toggle terminal drawer]")
        .expect("open drawer");
    app.wait_for(&format!("text:ready {index}"))
        .expect("terminal snapshot");
}

fn press(app: &mut Headless, name: &str) {
    app.press(&format!("role:button[{name}]")).expect(name);
    app.settle();
}

fn streams(app: &mut Headless, expected: &str) {
    press(app, "Check streams");
    assert!(
        app.screen()
            .shows(&format!("Streams: {expected}; collapsed terminal: false")),
        "terminal streams and usable grid: {:?}",
        app.screen().texts()
    );
}

#[test]
fn drawer_slots_keep_output_and_attachment_across_threads() {
    let _lock = FIXTURE.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(2);
    open(&mut app, 0);
    press(&mut app, "Next thread");
    open(&mut app, 1);
    assert!(!app.screen().shows("ready 0"));
    press(&mut app, "Output to first");
    press(&mut app, "First thread");
    app.wait_for("text:while hidden").expect("retained output");
    assert!(!app.screen().shows("ready 1"));
    streams(&mut app, "0,1");
}

#[test]
fn drawer_slots_evict_the_oldest_of_eleven_hidden_threads() {
    let _lock = FIXTURE.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(12);
    for index in 0..=10 {
        open(&mut app, index);
        if index < 10 {
            press(&mut app, "Next thread");
        }
    }
    streams(&mut app, "0,1,2,3,4,5,6,7,8,9,10,11");
    press(&mut app, "Next thread");
    open(&mut app, 11);
    streams(&mut app, "1,2,3,4,5,6,7,8,9,10,11");
}

#[test]
fn drawer_slots_release_a_closed_hidden_drawer() {
    let _lock = FIXTURE.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(2);
    open(&mut app, 0);
    press(&mut app, "Next thread");
    open(&mut app, 1);
    streams(&mut app, "0,1");
    press(&mut app, "Close first drawer");
    streams(&mut app, "1");
}

#[test]
fn drawer_slots_release_an_archived_hidden_thread() {
    let _lock = FIXTURE.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(2);
    open(&mut app, 0);
    press(&mut app, "Next thread");
    open(&mut app, 1);
    streams(&mut app, "0,1");
    press(&mut app, "Archive first thread");
    streams(&mut app, "1");
}

#[test]
fn drawer_slots_place_panel_terminals_beside_the_chat_drawer() {
    let _lock = FIXTURE.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(1);
    open(&mut app, 0);
    press(&mut app, "Toggle right panel");
    app.wait_for("text:Open a surface")
        .expect("workspace surface launcher");
    press(&mut app, "Terminal");
    app.wait_for("id:right-panel-terminal")
        .expect("terminal in the selected tab");
    let screen = app.screen();
    let nodes = screen.layout_nodes();
    let node = |id: &str| {
        nodes
            .iter()
            .find(|node| node.test_id.as_deref() == Some(id))
            .expect(id)
    };
    let drawer = node("thread-terminal-drawer");
    let panel = node("right-panel-terminal");
    assert!(drawer.bounds.size.width.0 > 0.0);
    assert!(panel.bounds.size.width.0 > 0.0);
    assert!(drawer.bounds.right() <= panel.bounds.origin.x);
    assert!(
        screen.shows("ready 0"),
        "the original drawer terminal is still on the chat side"
    );
    press(&mut app, "Resize panel to full width");
    app.wait_for_gone("text:ready 0", std::time::Duration::from_secs(1))
        .expect("maximized right panel hides chat");
    press(&mut app, "Output to first");
    press(&mut app, "Resize panel to full width");
    app.wait_for("text:while hidden")
        .expect("drawer kept output while maximized");
    streams(&mut app, "0");
}

fn calls(app: &mut Headless) -> String {
    press(app, "Check streams");
    app.screen()
        .texts()
        .into_iter()
        .find(|text| text.starts_with("Calls: "))
        .expect("RPC calls")
        .to_owned()
}

fn writes(app: &mut Headless, expected: &str) {
    let calls = calls(app);
    assert!(calls.contains(&format!("write=[{expected}]")), "{calls}");
}

#[test]
fn drawer_slots_button_switch_releases_terminal_focus() {
    let _lock = FIXTURE.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(2);
    open(&mut app, 0);
    app.press_key("a").expect("type in first drawer");
    writes(&mut app, "a");
    press(&mut app, "Next thread");
    app.press_key("b").expect("type after the switch");
    writes(&mut app, "a");
    press(&mut app, "First thread");
    app.press_key("c").expect("return without refocusing");
    writes(&mut app, "a");
}

#[test]
fn drawer_slots_timer_switch_releases_terminal_focus() {
    let _lock = FIXTURE.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(2);
    open(&mut app, 0);
    app.press_key("a").expect("type in first drawer");
    writes(&mut app, "a");
    press(&mut app, "Arm switch");
    app.wait(Duration::from_secs(5))
        .expect("advance the fixture clock");
    app.wait_for("text:Fixture thread 1")
        .expect("second thread selected");
    app.press_key("b").expect("type after the switch");
    app.press_key("c").expect("type after the switch");
    writes(&mut app, "a");
}

#[test]
fn drawer_slots_hidden_terminal_answers_program_queries() {
    let _lock = FIXTURE.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(2);
    open(&mut app, 0);
    press(&mut app, "Next thread");
    press(&mut app, "Query first terminal cursor");
    let counts = calls(&mut app);
    assert!(counts.contains("write=[\u{1b}["), "{counts:?}");
    assert!(counts.contains("R]"), "{counts:?}");
}

#[test]
fn drawer_slots_keeps_open_drawers_with_equal_thread_ids_in_two_environments() {
    let _lock = FIXTURE.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start_fixture(2, false, true);
    let drawer_id = |app: &Headless| {
        app.screen()
            .layout_nodes()
            .into_iter()
            .find(|node| !node.hidden && node.test_id.as_deref() == Some("thread-terminal-drawer"))
            .expect("one visible drawer")
            .id
    };
    open(&mut app, 0);
    let first_drawer = drawer_id(&app);
    press(&mut app, "Next thread");
    open(&mut app, 1);
    let second_drawer = drawer_id(&app);
    assert_ne!(first_drawer, second_drawer);
    press(&mut app, "Output to first");
    press(&mut app, "First thread");
    app.wait_for("text:while hidden")
        .expect("first environment retained its output");
    assert_eq!(drawer_id(&app), first_drawer, "first drawer remounted");
    assert!(!app.screen().shows("ready 1"));
    streams(&mut app, "0,1");
    press(&mut app, "Next thread");
    press(&mut app, "Close first drawer");
    app.wait_for("text:ready 1")
        .expect("closing the first drawer keeps the second visible");
    assert_eq!(drawer_id(&app), second_drawer, "second drawer remounted");
    streams(&mut app, "1");
}

#[test]
fn drawer_slots_switch_discards_the_script_checkout() {
    let _lock = FIXTURE.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(2);
    open(&mut app, 0);
    press(&mut app, "Set script checkout");
    press(&mut app, "Next thread");
    press(&mut app, "First thread");
    app.press("role:button[/^New Terminal/]")
        .expect("new drawer terminal");
    let calls = calls(&mut app);
    assert!(calls.contains("open=[/workspace/project]"), "{calls}");
}

#[test]
fn drawer_slots_waits_to_focus_until_the_drawer_is_visible() {
    let _lock = FIXTURE.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(1);
    press(&mut app, "Toggle right panel");
    press(&mut app, "Resize panel to full width");
    app.press_key("ctrl+j")
        .expect("open the drawer behind the maximized panel");
    assert!(!app.screen().shows("ready 0"));
    press(&mut app, "Resize panel to full width");
    app.wait_for("text:ready 0")
        .expect("drawer becomes visible");
    app.press_key("a")
        .expect("type into the requested terminal");
    writes(&mut app, "a");
}

#[test]
fn drawer_slots_ignores_a_deleted_row_still_in_the_shell_snapshot() {
    let _lock = FIXTURE.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(2);
    open(&mut app, 0);
    press(&mut app, "Next thread");
    open(&mut app, 1);
    streams(&mut app, "0,1");
    press(&mut app, "Mark first thread deleted");
    streams(&mut app, "1");
}

#[test]
fn drawer_slots_preserves_the_hidden_grid_when_the_window_resizes() {
    let _lock = FIXTURE.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(2);
    open(&mut app, 0);
    press(&mut app, "Next thread");
    open(&mut app, 1);
    let hidden_width = |app: &Headless| {
        app.screen()
            .layout_nodes()
            .into_iter()
            .find(|node| node.hidden && node.test_id.as_deref() == Some("thread-terminal-drawer"))
            .expect("hidden drawer is still laid out")
            .bounds
            .size
            .width
    };
    let initial_width = hidden_width(&app);
    let before = calls(&mut app);
    app.set_viewport(size(px(1000.0), px(700.0)))
        .expect("narrow window");
    app.settle();
    app.set_viewport(size(px(1600.0), px(1000.0)))
        .expect("wide window");
    app.settle();
    let after = calls(&mut app);
    assert_eq!(hidden_width(&app), initial_width);
    let count = |calls: &str, thread: &str| {
        calls
            .split_once("resize=[")
            .expect("resize calls")
            .1
            .split_once(']')
            .expect("end of resize calls")
            .0
            .split(',')
            .filter(|id| *id == thread)
            .count()
    };
    assert!(
        count(&after, "t1") > count(&before, "t1"),
        "{before} -> {after}"
    );
    assert_eq!(
        count(&after, "t0"),
        count(&before, "t0"),
        "{before} -> {after}"
    );
}

#[test]
fn drawer_slots_reserves_room_below_the_phone_composer() {
    let _lock = FIXTURE.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start_fixture(1, true, false);
    open(&mut app, 0);
    let nodes = app.screen().layout_nodes();
    let bounds = |id: &str| {
        nodes
            .iter()
            .find(|node| node.test_id.as_deref() == Some(id) && !node.hidden)
            .expect(id)
            .bounds
    };
    let drawer = bounds("thread-terminal-drawer");
    let composer = bounds("composer-editor");
    assert!(drawer.size.width.0 >= 389.0, "{drawer:?}");
    assert!(drawer.bottom().0 <= 844.5, "{drawer:?}");
    assert!(
        composer.bottom().0 <= drawer.origin.y.0 + 0.5,
        "{composer:?} overlaps {drawer:?}"
    );
}

#[test]
fn drawer_slots_does_not_claim_the_panels_default_terminal() {
    let _lock = FIXTURE.lock().unwrap_or_else(|error| error.into_inner());
    for publish_metadata in [false, true] {
        let mut app = start(2);
        press(&mut app, "Toggle right panel");
        app.wait_for("text:Open a surface")
            .expect("workspace surface launcher");
        press(&mut app, "Terminal");
        app.wait_for("text:ready 0")
            .expect("panel terminal attached first");
        if publish_metadata {
            press(&mut app, "List server terminals");
        }
        open(&mut app, 1);
        let calls = calls(&mut app);
        assert!(calls.contains("attach=[term-1,term-2]"), "{calls}");
        assert!(calls.contains("tabs=[term-2]"), "{calls}");
    }
}

#[test]
fn drawer_slots_discards_input_delivered_after_the_drawer_hides() {
    use nsh_core::{EventKind, EventPayload, ViewKind};
    let _lock = FIXTURE.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(2);
    open(&mut app, 0);
    let nodes = app.screen().layout_nodes();
    let drawer = nodes
        .iter()
        .find(|node| node.test_id.as_deref() == Some("thread-terminal-drawer"))
        .expect("drawer");
    let input = nodes
        .iter()
        .filter(|node| node.kind == ViewKind::Input)
        .find(|node| {
            let mut parent = node.parent;
            while let Some(node) = nodes.iter().find(|node| node.id == parent) {
                if node.id == drawer.id {
                    return true;
                }
                parent = node.parent;
            }
            false
        })
        .expect("terminal input")
        .id;
    press(&mut app, "Next thread");
    assert!(
        app.screen()
            .layout_nodes()
            .iter()
            .all(|node| node.id != input),
        "the hidden drawer cannot expose a native keyboard target"
    );
    app.engine().control().dispatch_event(
        input,
        EventKind::ChangeText,
        EventPayload::Text {
            text: "late input".into(),
            count: 1,
        },
    );
    app.settle();
    writes(&mut app, "");
}

#[test]
fn drawer_slots_does_not_display_panel_sessions_in_the_read_only_drawer() {
    let _lock = FIXTURE.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(2);
    open(&mut app, 0);
    press(&mut app, "Toggle right panel");
    app.wait_for("text:Open a surface")
        .expect("workspace surface launcher");
    press(&mut app, "Terminal");
    app.wait_for("text:ready 1")
        .expect("panel terminal attached");
    press(&mut app, "List server terminals");
    let calls = calls(&mut app);
    assert!(calls.contains("tabs=[term-1]"), "{calls}");
    press(&mut app, "Read terminals only");
    app.wait_for("text:No terminal sessions for this thread yet.")
        .expect("the panel session stays out of the read-only drawer");
}

#[test]
fn drawer_slots_removes_hidden_toolbar_and_tab_controls() {
    let _lock = FIXTURE.lock().unwrap_or_else(|error| error.into_inner());
    for (split, controls) in [
        (false, "thread-terminal-toolbar"),
        (true, "thread-terminal-tabs"),
    ] {
        let mut app = start(2);
        open(&mut app, 0);
        if split {
            app.press("role:button[/^New Terminal/]")
                .expect("create a second tab");
        }
        app.wait_for(&format!("id:{controls}"))
            .expect("drawer controls are mounted");
        press(&mut app, "Next thread");
        assert!(
            app.screen()
                .layout_nodes()
                .iter()
                .all(|node| node.test_id.as_deref() != Some(controls)),
            "{controls} still mounted in the hidden drawer"
        );
    }
}
