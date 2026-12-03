//! The floating browser (`ThreadPreviewMiniPlayer`) over a thread's chat: an agent's reveal
//! floats a server tab when the floating preference allows it, and the player moves, opens in the
//! right panel and closes.
use crate::support::DESKTOP;
use futures::FutureExt;
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::json;
use std::rc::Rc;
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    persistence::Record,
    platform::{Storage, StorageArea, StorageKey, StorageWrite},
    testing::{
        CallKind,
        environment::{FakeEnvironment, NOW},
    },
    types::{EnvironmentId, ThreadId, ThreadKey},
};
use t3_contracts::{
    orchestration_v2::OrchestrationV2CreationSource, settings::ClientSettingsSchema,
};
use t3_ui::{
    app::provide_client_services,
    runtime::{Rt, host::Choice},
    screens::{
        panel::{PanelRegistry, panel_host, right_panel_tabs},
        preview::mini_player::MiniPlayerHost,
    },
    state::nav::{Navigator, Route},
    ui::toast::{Position, toast_provider},
};

const PLAYER: &str = "role:group[Floating browser preview]";

#[derive(Clone, PartialEq, Props)]
struct FixtureProps {
    auto_show: bool,
    /// The first preview-event subscription fails on the server.
    garbled: bool,
    /// A 200-point composer spans the chat's bottom.
    composer: bool,
}

fn session(tab: &str, reveal: bool) -> serde_json::Value {
    json!({
        "threadId":"thread","tabId":tab,"runtime":"server","updatedAt":NOW,"reveal":reveal,
        "canGoBack":false,"canGoForward":false,
        "navStatus":{"_tag":"Success","url":"https://agent.example/","title":"Agent page"}
    })
}

#[component]
fn MiniFixture(props: FixtureProps) -> impl IntoElement {
    t3_ui::theme::install(&Default::default());
    let owner = Owner::current();
    let run: Spawner = Rc::new(move |task| {
        owner.run(|| {
            spawn(task);
        });
    });
    let server = FakeEnvironment::new("preview-host", run.clone());
    server.set_permissions(&[
        "orchestration:read",
        "orchestration:operate",
        "preview:operate",
    ]);
    for method in ["preview.list", "preview.open", "preview.close"] {
        server.register(method, CallKind::Unary);
    }
    for method in ["subscribePreviewEvents", "subscribeDiscoveredLocalServers"] {
        server.register(method, CallKind::Stream);
    }
    // The list is the baseline: the tab already there never floats; the agent's new one does.
    let list = json!({"sessions":[session("baseline", true)],"serverEpoch":"epoch","revision":1});
    for _ in 0..4 {
        server.reply("preview.list", Ok(list.clone()));
    }
    let opened = |tab: &str, revision: u64, force: Option<bool>| {
        let mut snapshot = session(tab, true);
        if let Some(force) = force {
            snapshot["revealRequest"] = json!({"id": format!("{tab}-request"), "force": force});
        }
        json!({
            "type":"opened","threadId":"thread","tabId":tab,"createdAt":NOW,
            "serverEpoch":"epoch","revision":revision,"snapshot":snapshot
        })
    };
    // With the preference off, only the second (forced) reveal may float; seeing it float proves
    // the first one was read and skipped.
    // The first subscription fails on the server; the client must subscribe again to see the
    // reveal on the next one.
    if props.garbled {
        let failing = server.stream_results("subscribePreviewEvents");
        failing
            .unbounded_send(Err(
                json!({"_tag":"PreviewUnavailableError","message":"restarting"}),
            ))
            .expect("fail the first subscription");
    }
    let events = if props.auto_show {
        vec![opened("agent-tab", 2, None)]
    } else {
        vec![
            opened("agent-tab", 2, None),
            opened("forced-tab", 3, Some(true)),
        ]
    };
    for _ in 0..4 {
        server.stream_snapshot("subscribePreviewEvents", events.clone());
    }
    server.stream_snapshot(
        "subscribeDiscoveredLocalServers",
        vec![json!({"servers":[],"scannedAt":NOW})],
    );
    let platform = server.platform();
    let settings: ClientSettingsSchema = serde_json::from_value(json!({
        "browserAutoShowFloatingPreview": props.auto_show
    }))
    .expect("settings");
    let key = StorageKey::new("client-settings", None, "t3code:client-settings:v1");
    let record = Record::new(&key.namespace, None, &key.record, 1, settings);
    futures::executor::block_on(platform.write(
        StorageArea::Ordinary,
        vec![StorageWrite {
            key,
            value: Some(serde_json::to_vec(&record).expect("encode")),
        }],
    ))
    .expect("seed settings");
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        platform,
        store.clone(),
        OrchestrationV2CreationSource::Web,
        run.clone(),
    );
    provide_context(Rt::new(store, Rc::new(client.clone()), Choice::Client));
    provide_context(Navigator::new(Route::Home));
    let paired = signal(false);
    let pair = client.pair(server.pairing());
    let preferences = client.composer_preferences();
    run(async move {
        pair.await.expect("pair preview host");
        preferences.load().await.expect("load settings");
        paired.set(true);
    }
    .boxed_local());
    provide_client_services(&client);
    let registry = use_context::<PanelRegistry>().expect("registry");
    let mini = use_context::<MiniPlayerHost>().expect("mini-player host");
    let host = panel_host();
    let thread = ThreadKey {
        environment: EnvironmentId("preview-host".into()),
        thread: ThreadId("thread".into()),
    };
    let canvas = signal((1_000.0_f32, 700.0_f32));
    let inspection = signal(String::new());
    {
        let mini = mini.clone();
        let thread = thread.clone();
        on_key("f9", move |_| {
            inspection.set(match mini.player(&thread) {
                Some(player) => format!(
                    "Floating {} at {:?}",
                    player.tab_id,
                    player.position.map(|position| (position.x, position.y))
                ),
                None => "No floating browser".into(),
            });
        });
    }
    let widths = signal(String::new());
    {
        let mini = mini.clone();
        let thread = thread.clone();
        on_key("f8", move |_| {
            widths.set(format!(
                "Width {:?}",
                mini.player(&thread).and_then(|player| player.width)
            ));
        });
    }
    let composer = props.composer;
    let obstacles = computed(move || t3_client::preview::mini_player::Obstacles {
        composer: composer.then_some((
            t3_client::preview::mini_player::Span {
                left: 0.0,
                right: 1_000.0,
            },
            200.0,
        )),
        details_card: None,
    });
    let overlay_thread = thread.clone();
    let content = view()
        .w_full()
        .h_full()
        .child(text(move || inspection.get()))
        .child(text(move || widths.get()))
        .child(when(paired, move || {
            view()
                .w(px(1_000.0))
                .h(px(700.0))
                .app_class(t3_ui::theme::tw("relative"))
                .child(mini.overlay(overlay_thread.clone(), canvas, obstacles))
        }))
        .child(right_panel_tabs(host, thread, registry, view()));
    toast_provider(content, Position::BottomRight)
}

fn start(auto_show: bool) -> Headless {
    start_with(auto_show, false, false)
}

fn start_with(auto_show: bool, garbled: bool, composer: bool) -> Headless {
    Headless::start(EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        environment: nsh_core::platform::Environment {
            os: nsh_core::platform::Os::Linux,
            idiom: nsh_core::platform::Idiom::Desktop,
            ..Default::default()
        },
        ..EngineConfig::new(Root::new::<MiniFixture>(move || FixtureProps {
            auto_show,
            garbled,
            composer,
        }))
    })
    .expect("headless mini-player")
}

fn inspect(app: &mut Headless, expected: &str) {
    app.press_key("f9").expect("inspect");
    app.wait_for(expected).expect(expected);
}

#[test]
fn an_agent_reveal_floats_over_the_chat_and_opens_in_the_right_panel() {
    let mut app = start(true);
    app.wait_for(PLAYER).expect("the revealed tab floats");
    inspect(&mut app, "Floating agent-tab at None");
    app.press("role:button[Open in right panel]")
        .expect("open in panel");
    inspect(&mut app, "No floating browser");
    assert!(!app.screen().matches(PLAYER).expect("selector"));
}

#[test]
fn with_auto_show_off_only_a_forced_reveal_floats() {
    let mut app = start(false);
    app.wait_for(PLAYER).expect("the forced reveal floats");
    inspect(&mut app, "Floating forced-tab at None");
}

#[test]
fn dragging_the_grip_moves_the_player_inside_the_chat_and_close_removes_it() {
    let mut app = start(true);
    app.wait_for(PLAYER).expect("floating");
    app.drag(
        "id:preview-mini-player-grip",
        point(px(-300.0), px(5_000.0)),
    )
    .expect("drag the grip");
    // Dragged far past the bottom: clamped to the chat, 12 points from its edge.
    inspect(&mut app, "Floating agent-tab at Some((368.0, 488.0))");
    app.press("role:button[Close floating preview]")
        .expect("close");
    inspect(&mut app, "No floating browser");
}

/// The web follows a thread's preview state for the life of the page; a subscription that fails
/// does not stop it noticing the next reveal.
#[test]
fn a_failed_subscription_does_not_stop_following_reveals() {
    let mut app = start_with(true, true, false);
    app.wait_for(PLAYER)
        .expect("the reveal after the bad event still floats");
    inspect(&mut app, "Floating agent-tab at None");
}

fn player_bounds(app: &Headless) -> Bounds<Points> {
    app.screen()
        .layout_nodes()
        .into_iter()
        .find(|node| node.test_id.as_deref() == Some("preview-mini-player"))
        .expect("the floating player")
        .bounds
}

/// The player keeps clear of the composer: dragged far down, it stops above it.
#[test]
fn a_drag_stops_above_the_composer() {
    let mut app = start_with(true, false, true);
    app.wait_for(PLAYER).expect("floating");
    app.drag(
        "id:preview-mini-player-grip",
        point(px(-300.0), px(5_000.0)),
    )
    .expect("drag the grip");
    // 700 tall, a 200-point composer, a 200-point player and the 12-point gap.
    inspect(&mut app, "Floating agent-tab at Some((368.0, 288.0))");
}

/// Like the web's pointer capture, the player follows the finger while it is down, and the
/// store learns only where it was let go.
#[test]
fn the_player_follows_a_drag_before_it_ends() {
    let mut app = start(true);
    app.wait_for(PLAYER).expect("floating");
    let before = player_bounds(&app);
    app.drag_and_hold("id:preview-mini-player-grip", point(px(-100.0), px(50.0)))
        .expect("hold mid-drag");
    let during = player_bounds(&app);
    assert_eq!(
        (during.origin.x.0, during.origin.y.0),
        (before.origin.x.0 - 100.0, before.origin.y.0 + 50.0),
        "moved with the finger"
    );
    inspect(&mut app, "Floating agent-tab at None");
    app.drop_held().expect("let go");
    app.press_key("f9").expect("inspect");
    app.wait_for("text:/^Floating agent-tab at Some/")
        .expect("stored where it was let go");
}

/// `RESIZE_HANDLES`: a corner resizes along the source's aspect ratio and the width is kept.
#[test]
fn a_corner_handle_resizes_the_player() {
    let mut app = start(true);
    app.wait_for(PLAYER).expect("floating");
    app.press_key("f8").expect("inspect width");
    app.wait_for("Width None").expect("default width");
    app.drag(
        "id:preview-mini-player-resize-southwest",
        point(px(-160.0), px(100.0)),
    )
    .expect("drag the bottom-left corner");
    app.press_key("f8").expect("inspect width");
    app.wait_for("Width Some(480.0)")
        .expect("wider by the drag");
    let bounds = player_bounds(&app);
    assert_eq!((bounds.size.width.0, bounds.size.height.0), (480.0, 300.0));
}
