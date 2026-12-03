use std::{rc::Rc, sync::Mutex};

use futures::channel::mpsc::UnboundedSender;
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::{Value, json};
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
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
}

#[component]
fn Fixture(props: FixtureProps) -> impl IntoElement {
    let count = props.count;
    let owner = Owner::current();
    let spawn_on_ui: Spawner = Rc::new(move |future| {
        owner.run(|| watch(future));
    });
    let server = FakeEnvironment::new("env", spawn_on_ui.clone());
    let ids: Vec<_> = (0..count).map(|index| thread(index).thread.0).collect();
    server.set_shell(shell(
        &ids.iter()
            .map(|id| (id.as_str(), id.as_str()))
            .collect::<Vec<_>>(),
    ));
    server.set_permissions(&["orchestration:read", "terminal:read", "terminal:operate"]);
    let outputs: Outputs = ids
        .iter()
        .enumerate()
        .map(|(index, id)| {
            let output = server.terminal_stream(TerminalStream::Attach);
            output.unbounded_send(json!({"type":"snapshot","snapshot":{
            "threadId":id,"terminalId":"term-1","cwd":"/workspace/project",
            "worktreePath":null,"status":"running","pid":1,"history":format!("ready {index}\r\n"),
            "exitCode":null,"exitSignal":null,"label":"","updatedAt":NOW
        }})).expect("snapshot queued");
            output
        })
        .collect();
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        server.platform(),
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawn_on_ui,
    );
    let terminals = client.terminals();
    let pairing = client.pair(server.pairing());
    let nav = stored(None::<Navigator>);
    let panel = stored(None::<crate::screens::panel::PanelHost>);
    let maximized = signal(false);
    let index = signal(0_usize);
    let outputs = stored(outputs);
    let check = signal(String::new());
    let resize_requests = server.clone();
    watch(async move {
        pairing.await.expect("fake paired");
    });

    let close = terminals.clone();
    view().w_full().h_full()
        .child(view().flex_row()
            .child(nsh_base::button().child(text(SharedString::from("Next thread"))).on_press(move || {
                let next = index.get_untracked() + 1;
                assert!(next < count);
                index.set(next);
                nav.get().expect("navigator").open(Route::Thread(thread(next)));
            }))
            .child(nsh_base::button().child(text(SharedString::from("First thread"))).on_press(move || {
                index.set(0);
                nav.get().expect("navigator").open(Route::Thread(thread(0)));
            }))
            .child(nsh_base::button().child(text(SharedString::from("Check streams"))).on_press(move || {
                let connected = outputs.with(|outputs| {
                    outputs.iter().enumerate().filter(|(_, stream)| !stream.is_closed())
                        .map(|(index, _)| index.to_string()).collect::<Vec<_>>().join(",")
                });
                let collapsed = resize_requests.calls("terminal.resize").iter()
                    .any(|size| size["cols"] == 1 || size["rows"] == 1);
                check.set(format!("Streams: {connected}; collapsed terminal: {collapsed}"));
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
            .child(text(move || check.get())))
        .child(app_tree(Rt::new(store, Rc::new(client.clone()), Choice::Client), Route::Home, move || {
            nav.replace(use_context::<Navigator>());
            panel.replace(Some(workspace_panel_host()));
            provide_client_services(&client);
        }))
}

fn start(count: usize) -> Headless {
    let mut app = Headless::start(EngineConfig {
        ui_sets: crate::registries(),
        viewport: size(px(1440.0), px(900.0)),
        environment: nsh_core::platform::Environment {
            os: nsh_core::platform::Os::Linux,
            idiom: nsh_core::platform::Idiom::Desktop,
            ..Default::default()
        },
        ..EngineConfig::new(Root::new::<Fixture>(move || FixtureProps { count }))
    })
    .expect("terminal workspace");
    app.wait_for("text:t0").expect("first thread listed");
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
