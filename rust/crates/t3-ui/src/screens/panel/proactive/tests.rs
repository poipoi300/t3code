use super::*;
use crate::{
    runtime::{Rt, host::Choice},
    screens::panel::{Action, workspace_panel_host},
    state::nav::{Route, navigator},
};
use futures::FutureExt;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::{Headless, WAIT};
use serde_json::{Value, json};
use t3_client::{
    ClientStore,
    composition::Spawner,
    persistence::Record,
    platform::StorageKey,
    testing::{
        CallKind,
        environment::{FakeEnvironment, projection, shell},
    },
    types::{EnvironmentId, SyncAction, ThreadId},
};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

const AT: &str = "2026-11-30T12:00:00.000Z";
const STATUS: &str = "subscribeVcsStatus";
const MAXIMIZE: &str = "role:button[Maximize panel]";
const RESTORE: &str = "role:button[Restore panel size]";

#[derive(Clone, PartialEq, Props)]
struct FixtureProps {
    width: f32,
    linked: u64,
    enabled: bool,
    embedded: bool,
    native_pr_capability: bool,
    reject_pr_detail: bool,
    files: u64,
    lines: u64,
    git: bool,
}

fn pr(number: u64) -> Value {
    json!({
        "projectId":"project","repository":"org/widget","number":number,
        "url":format!("https://github.com/org/widget/pull/{number}")
    })
}

fn link(number: u64) -> Value {
    json!({
        "host":"github.com","repository":"org/widget","number":number,
        "url":pr(number)["url"],"source":"manual","linkedAt":AT,"snapshot":null,"stack":null
    })
}

fn shell_with_links(links: &[u64]) -> Value {
    let mut shell = shell(&[("thread", "Panel fixture")]);
    if let Some(&first) = links.first() {
        shell["threads"][0]["linkedPullRequest"] = pr(first);
        shell["threads"][0]["pullRequests"] =
            json!(links.iter().copied().map(link).collect::<Vec<_>>());
    }
    shell
}

fn install_shell(store: &ClientStore, key: &ThreadKey, links: &[u64]) {
    let session = store.snapshot().environments[&key.environment].session;
    let snapshot = serde_json::from_value(shell_with_links(links)).expect("fixture shell");
    assert_eq!(
        store.update_shell(&key.environment, session, |shell| {
            shell.snapshot = Some(Rc::new(snapshot));
            true
        }),
        SyncAction::Applied,
    );
}

fn install_run(
    store: &ClientStore,
    key: &ThreadKey,
    complete: bool,
    checkpoint: Option<(u64, u64)>,
) {
    let mut projection = projection("thread", "Panel fixture", json!([]), json!([]));
    projection["runs"] = json!([{
        "id":"run","threadId":"thread","ordinal":1,"providerInstanceId":"codex",
        "modelSelection":projection["thread"]["modelSelection"],"providerThreadId":"pt",
        "userMessageId":"prompt","rootNodeId":null,"activeAttemptId":null,
        "status":if complete {"completed"} else {"running"},
        "requestedAt":AT,"startedAt":AT,"completedAt":complete.then_some(AT),
        "checkpointId":checkpoint.map(|_| "checkpoint"),"contextHandoffId":null
    }]);
    if let Some((files, lines)) = checkpoint {
        projection["checkpoints"] = json!([{
            "id":"checkpoint","scopeId":"scope","threadId":"thread","nodeId":"node",
            "runId":"run","parentCheckpointId":null,"ordinalWithinScope":1,"appRunOrdinal":1,
            "ref":"ref","status":"ready","capturedAt":AT,
            "files":[{"path":"a.rs","kind":"modified","additions":lines,"deletions":0}],
            "filesTotal":{"count":files,"additions":lines,"deletions":0}
        }]);
    }
    let projection = serde_json::from_value(projection).expect("fixture projection");
    let session = store.snapshot().environments[&key.environment].session;
    assert_eq!(
        store.update_thread(key, session, |thread| {
            thread.projection = Some(Rc::new(projection));
            true
        }),
        SyncAction::Applied,
    );
}

#[component]
fn Fixture(props: FixtureProps) -> impl IntoElement {
    let owner = TaskOwner::here();
    let spawner: Spawner = Rc::new(move |job| owner.spawn(job));
    let fake = FakeEnvironment::new("env", spawner.clone());
    let settings_key = "t3code:client-settings:v1";
    let reply = stored(Some(fake.defer_read(StorageKey::new(
        "client-settings",
        None,
        settings_key,
    ))));
    on_key("f1", move |_| {
        let record = Record::new(
            "client-settings",
            None,
            settings_key,
            1,
            json!({"proactivePanelsEnabled":props.enabled}),
        );
        reply
            .replace(None)
            .expect("initial settings read")
            .send(Some(serde_json::to_vec(&record).expect("encode settings")))
            .expect("hydration is still waiting");
    });
    let store = ClientStore::default();
    let key = ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("thread".into()),
    };
    let client = ClientRuntime::new(
        fake.platform(),
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let ready = signal(false);
    if props.git {
        fake.set_shell(shell_with_links(&[]));
        fake.set_thread(
            "thread",
            projection("thread", "Panel fixture", json!([]), json!([])),
        );
        fake.register(STATUS, CallKind::Stream);
        let streams = [fake.stream_updates(STATUS), fake.stream_updates(STATUS)];
        on_key("f8", move |_| {
            for status in &streams {
                status.unbounded_send(json!({"_tag":"localUpdated","local":{
                    "isRepo":true,"hasPrimaryRemote":false,"isDefaultRef":false,"refName":"main",
                    "hasWorkingTreeChanges":false,"workingTree":{"files":[],"insertions":0,"deletions":0}
                }})).expect("send Git status");
            }
        });
        let pairing = client.clone();
        let live = client.store().clone();
        let setup_key = key.clone();
        spawner(
            async move {
                pairing.pair(fake.pairing()).await.expect("pair fixture");
                pairing.open_thread(&setup_key);
                let mut changes = live.subscribe();
                while live.shared_thread(&setup_key).is_none() {
                    changes.next().await.expect("live projection");
                }
                ready.set(true);
            }
            .boxed_local(),
        );
    } else {
        store.begin_session(key.environment.clone());
        let links = [17, 18];
        install_shell(
            &store,
            &key,
            &links[..usize::try_from(props.linked).unwrap()],
        );
        ready.set(true);
    }

    let update = store.clone();
    let config_key = key.clone();
    on_key("f3", move |_| {
        let mut config: Value = serde_json::from_str(
            include_str!("../../../../../../fixtures/samples/ServerConfig.jsonl")
                .lines()
                .next()
                .expect("example config"),
        )
        .expect("config JSON");
        config["environment"]["environmentId"] = json!("env");
        let capabilities = config["environment"]["capabilities"]
            .as_object_mut()
            .expect("fixture capabilities");
        if props.native_pr_capability {
            capabilities.remove("pullRequests");
            capabilities.insert("linkedThreadRefreshes".into(), json!(true));
        }
        if !props.native_pr_capability || props.reject_pr_detail {
            capabilities.insert("pullRequests".into(), json!(!props.reject_pr_detail));
        }
        let session = update.snapshot().environments[&config_key.environment].session;
        assert!(update.set_config(
            &config_key.environment,
            session,
            serde_json::from_value(config).unwrap()
        ));
    });
    let updates = store.clone();
    let run_key = key.clone();
    on_key("f2", move |_| install_run(&updates, &run_key, false, None));
    let updates = store.clone();
    let run_key = key.clone();
    on_key("f6", move |_| install_run(&updates, &run_key, true, None));
    let updates = store.clone();
    let run_key = key.clone();
    on_key("f7", move |_| {
        install_run(&updates, &run_key, true, Some((props.files, props.lines)))
    });
    let updates = store.clone();
    let relink_key = key.clone();
    on_key("f9", move |_| install_shell(&updates, &relink_key, &[18]));

    let rt = Rt::new(store, Rc::new(client.clone()), Choice::Client);
    let report = signal(String::new());
    let route = if props.embedded {
        Route::Home
    } else {
        Route::Thread(key.clone())
    };
    let tree = crate::app::app_tree(rt, route, move || {
        crate::app::provide_client_services(&client);
        let host = workspace_panel_host();
        if props.embedded {
            observe(host, key.clone(), true);
        }
        let toggle_key = key.clone();
        on_key("f4", move |_| {
            host.apply(&toggle_key, Action::Open("files".into()))
        });
        let toggle_key = key.clone();
        on_key("f5", move |_| {
            host.apply(&toggle_key, Action::ToggleVisibility)
        });
        let choose_key = key.clone();
        on_key("f10", move |_| {
            let pr = serde_json::from_value(pr(17)).expect("selected PR");
            host.apply(&choose_key, Action::OpenSurface(pull_request_surface(&pr)));
        });
        let route = navigator();
        let show_thread = signal(true);
        let panel_key = key.clone();
        on_key("f12", move |_| {
            show_thread.update(|shown| *shown = !*shown);
            if show_thread.get_untracked() {
                route.open(Route::Thread(panel_key.clone()));
            } else {
                route.open(Route::Home);
            }
        });
        let state = host.panel(key);
        let preferences = use_context::<Inputs>().expect("bound preferences").enabled;
        effect(move || {
            let state = state.get();
            let surface = match state.active().map(|surface| &surface.content) {
                Some(SurfaceContent::PullRequest { number, .. }) => format!("PR {number}"),
                _ => state.active().map_or("closed", Surface::kind).to_owned(),
            };
            report.set(format!(
                "ready={} preferences={:?} panel={surface} maximized={} turn={}",
                ready.get(),
                preferences.get(),
                state.maximized == Some(true),
                state.proactive_diff_turn_id.as_deref().unwrap_or("-"),
            ));
        });
    });
    view()
        .flex_1()
        .child(tree)
        .child(text(move || report.get()))
}

fn mount(props: FixtureProps) -> Headless {
    let mut app = Headless::start(EngineConfig {
        viewport: size(
            px(if props.width > 0.0 {
                props.width
            } else {
                1440.0
            }),
            px(840.0),
        ),
        environment: nsh_core::platform::Environment {
            os: nsh_core::platform::Os::Linux,
            idiom: nsh_core::platform::Idiom::Desktop,
            reduce_motion: true,
            ..Default::default()
        },
        ui_sets: crate::registries(),
        ..EngineConfig::new(Root::new::<Fixture>(move || props.clone()))
    })
    .expect("headless workspace");
    app.wait_for("text:/^ready=true /")
        .expect("fixture started");
    app
}

fn key(app: &mut Headless, name: &str) {
    app.press_key(name)
        .unwrap_or_else(|error| panic!("{name}: {error}"));
}

fn assert_panel(app: &mut Headless, expected: &str) {
    app.wait_for(&format!("text:/ panel={expected} /"))
        .unwrap_or_else(|error| panic!("{error}"));
}

fn panel_width(app: &Headless) -> Points {
    app.screen()
        .layout_nodes()
        .into_iter()
        .find(|node| node.test_id.as_deref() == Some("workspace-panel-host"))
        .expect("mounted panel host")
        .bounds
        .size
        .width
}

#[test]
fn mounted_workspace_maximizes_restores_and_removes_the_closed_control() {
    let mut app = mount(Default::default());
    key(&mut app, "f1");
    app.wait_for("id:thread-workspace-canvas")
        .expect("the workspace mounts after settings hydration");
    key(&mut app, "f4");
    app.wait_for(MAXIMIZE).expect("workspace maximize control");
    assert_panel(&mut app, "files");
    app.drag("id:workspace-panel-resize", point(px(-45.0), px(0.0)))
        .expect("resize before maximizing");
    let prior = panel_width(&app);
    app.press(MAXIMIZE).expect("maximize from workspace header");
    app.wait_for(RESTORE)
        .expect("restore control replaces maximize");
    assert!(panel_width(&app) > prior);
    assert_panel(&mut app, "files");
    app.press(RESTORE).expect("restore from workspace header");
    app.wait_for(MAXIMIZE).expect("restore prior layout");
    assert_eq!(panel_width(&app), prior);

    key(&mut app, "f5");
    app.wait_for_gone(MAXIMIZE, WAIT)
        .expect("maximize removed when closed");
    assert!(!app.screen().matches(RESTORE).unwrap());
    assert!(
        app.press(MAXIMIZE).is_err(),
        "closed control has no pointer target"
    );
    key(&mut app, "tab");
    key(&mut app, "space");
    assert!(
        app.screen()
            .matches("text:/ panel=closed maximized=false /")
            .unwrap()
    );
}

#[test]
fn proactive_pr_waits_for_hydration_and_capabilities() {
    let mut app = mount(FixtureProps {
        linked: 1,
        enabled: true,
        ..Default::default()
    });
    app.wait_for("text:/ preferences=None panel=closed /")
        .expect("settings read is pending");
    key(&mut app, "f1");
    app.wait_for(r"text:/ preferences=Some\(true\) /")
        .expect("setting hydrated");
    assert_panel(&mut app, "closed");
    key(&mut app, "f3");
    assert_panel(&mut app, "PR 17");
}

#[test]
fn native_pr_capability_opens_detail_unless_explicitly_disabled() {
    for reject_pr_detail in [false, true] {
        let mut app = mount(FixtureProps {
            linked: 1,
            enabled: true,
            native_pr_capability: true,
            reject_pr_detail,
            ..Default::default()
        });
        key(&mut app, "f1");
        app.wait_for(r"text:/ preferences=Some\(true\) /")
            .expect("setting hydrated");
        key(&mut app, "f3");
        assert_panel(
            &mut app,
            if reject_pr_detail {
                "pull-requests"
            } else {
                "PR 17"
            },
        );
    }
}

#[test]
fn proactive_several_pull_requests_open_the_mounted_list() {
    let mut app = mount(FixtureProps {
        linked: 2,
        enabled: true,
        ..Default::default()
    });
    key(&mut app, "f3");
    assert_panel(&mut app, "closed");
    key(&mut app, "f1");
    assert_panel(&mut app, "pull-requests");
    app.wait_for("text:#17").expect("first linked request");
    app.wait_for("text:#18").expect("second linked request");
}

#[test]
fn proactive_pr_respects_settings_and_the_two_other_placements() {
    for (enabled, embedded, width) in [
        (false, false, 1440.0),
        (true, true, 1440.0),
        (true, false, 820.0),
    ] {
        let mut app = mount(FixtureProps {
            linked: 1,
            enabled,
            embedded,
            width,
            ..Default::default()
        });
        key(&mut app, "f1");
        app.wait_for(&format!(r"text:/ preferences=Some\({enabled}\) /"))
            .expect("setting hydrated");
        key(&mut app, "f3");
        assert!(app.settle());
        assert_panel(&mut app, "closed");
    }
}

#[test]
fn following_the_selected_pr_works_with_proactive_opening_off() {
    let mut app = mount(FixtureProps {
        linked: 1,
        ..Default::default()
    });
    key(&mut app, "f1");
    app.wait_for(r"text:/ preferences=Some\(false\) /")
        .expect("proactive opening is off");
    key(&mut app, "f3");
    key(&mut app, "f10");
    assert_panel(&mut app, "PR 17");
    key(&mut app, "f2");
    key(&mut app, "f9");
    assert_panel(&mut app, "PR 18");
}

#[test]
fn later_manual_close_or_selection_wins_when_pr_capabilities_arrive() {
    for close in [true, false] {
        let mut app = mount(FixtureProps {
            linked: 1,
            enabled: true,
            ..Default::default()
        });
        key(&mut app, "f1");
        app.wait_for(r"text:/ preferences=Some\(true\) /")
            .expect("proactive opening is on");
        key(&mut app, "f4");
        assert_panel(&mut app, "files");
        if close {
            key(&mut app, "f5");
        }
        key(&mut app, "f3");
        assert!(app.settle());
        assert_panel(&mut app, if close { "closed" } else { "files" });
    }
}

#[test]
fn completed_diff_waits_for_git_and_meets_the_web_thresholds() {
    for (files, lines, opens) in [(2, 49, false), (3, 1, true), (1, 50, true)] {
        let mut app = mount(FixtureProps {
            enabled: true,
            git: true,
            files,
            lines,
            ..Default::default()
        });
        key(&mut app, "f1");
        app.wait_for(r"text:/ preferences=Some\(true\) /")
            .expect("proactive opening is on");
        key(&mut app, "f2");
        key(&mut app, "f6");
        assert_panel(&mut app, "closed");
        key(&mut app, "f7");
        assert_panel(&mut app, "closed");
        key(&mut app, "f8");
        assert!(app.settle());
        assert_panel(&mut app, if opens { "diff" } else { "closed" });
    }
}

#[test]
fn revisiting_a_thread_offers_the_diff_that_completed_while_away() {
    let mut app = mount(FixtureProps {
        enabled: true,
        git: true,
        files: 3,
        lines: 50,
        ..Default::default()
    });
    key(&mut app, "f1");
    app.wait_for("id:thread-workspace-canvas")
        .expect("initial workspace");
    assert_panel(&mut app, "closed");
    key(&mut app, "f8");
    key(&mut app, "f12");
    app.wait_for_gone("id:thread-workspace-canvas", WAIT)
        .expect("left the thread");
    key(&mut app, "f7");
    key(&mut app, "f12");
    app.wait_for("id:thread-workspace-canvas")
        .expect("reopened the thread");
    assert_panel(&mut app, "diff");
}

#[test]
fn a_later_manual_close_refuses_the_diff_and_records_the_offer() {
    let mut app = mount(FixtureProps {
        enabled: true,
        git: true,
        files: 3,
        lines: 50,
        ..Default::default()
    });
    key(&mut app, "f1");
    app.wait_for(r"text:/ preferences=Some\(true\) /")
        .expect("proactive opening is on");
    key(&mut app, "f2");
    key(&mut app, "f8");
    key(&mut app, "f4");
    assert_panel(&mut app, "files");
    key(&mut app, "f5");
    key(&mut app, "f7");
    app.wait_for("text:/ panel=closed maximized=false turn=run$/")
        .expect("declined completion recorded");
    key(&mut app, "f12");
    key(&mut app, "f12");
    assert_panel(&mut app, "closed");
}
