//! SB-LIST: drive the production list from canonical store projections, including recycled cells.

use std::{cell::RefCell, rc::Rc};

use futures::{FutureExt, StreamExt, future::LocalBoxFuture, stream::LocalBoxStream};
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::{Value, json};
use t3_client::{
    ClientStore,
    connection::{ConnectionFailure, ConnectionState, FailureKind, PairingInput, Phase},
    types::{EnvironmentId, ThreadKey},
};
use t3_ui::{
    runtime::{
        Rt,
        backend::{Backend, EnvironmentEntry, SendError},
        host::Choice,
    },
    screens::sidebar::{sidebar, sidebar_state},
    state::{
        nav::{Navigator, Route},
        panels::Panels,
    },
};

use crate::support::{DESKTOP, PHONE, pair, start};

struct FixtureBackend {
    entries: Rc<RefCell<Vec<EnvironmentEntry>>>,
    receiver: RefCell<Option<LocalBoxStream<'static, ()>>>,
}

impl Backend for FixtureBackend {
    fn pair(
        &self,
        _: PairingInput,
    ) -> LocalBoxFuture<'static, Result<EnvironmentId, ConnectionFailure>> {
        futures::future::ready(Err(ConnectionFailure::new(
            FailureKind::Unsupported,
            "Fixture has no pairing endpoint",
        )))
        .boxed_local()
    }
    fn environments(&self) -> Vec<EnvironmentEntry> {
        self.entries.borrow().clone()
    }
    fn changes(&self) -> LocalBoxStream<'static, ()> {
        self.receiver
            .borrow_mut()
            .take()
            .expect("one runtime subscriber")
    }
    fn open_thread(&self, _: &ThreadKey) {}
    fn close_thread(&self, _: &ThreadKey) {}
    fn send_message(
        &self,
        _: &ThreadKey,
        _: String,
    ) -> LocalBoxFuture<'static, Result<(), SendError>> {
        futures::future::ready(Err(SendError::Disconnected)).boxed_local()
    }
}

fn project(id: &str) -> Value {
    json!({"id":id,"title":id,"workspaceRoot":format!("/workspace/{id}"),"defaultModelSelection":null,
        "scripts":[],"createdAt":"2026-11-13T10:00:00.000Z","updatedAt":"2026-11-13T10:00:00.000Z"})
}

fn thread(id: &str, title: &str, project: &str) -> Value {
    json!({
        "id":id,"projectId":project,"title":title,
        "providerInstanceId":"codex","modelSelection":{"instanceId":"codex","model":"gpt-5.4"},
        "runtimeMode":"full-access","interactionMode":"default","branch":null,"worktreePath":null,
        "lineage":{"rootThreadId":id,"parentThreadId":null,"relationshipToParent":null},
        "forkedFrom":null,"activeProviderThreadId":null,"latestRunId":null,"activeRunId":null,
        "status":"idle","pendingRuntimeRequest":null,"latestVisibleMessage":null,"latestUserMessageAt":null,
        "hasActionableProposedPlan":false,"itemCount":0,"visibleItemCount":0,
        "createdBy":"user","creationSource":"web","createdAt":"2026-11-13T10:00:00.000Z",
        "updatedAt":"2026-11-13T10:00:00.000Z","archivedAt":null,"settledOverride":null,"settledAt":null,"deletedAt":null
    })
}

fn install(store: &ClientStore, environment: &str, threads: Vec<Value>) {
    let environment = EnvironmentId(environment.into());
    let session = store.begin_session(environment.clone());
    store.apply_shell(
        &environment,
        session,
        vec![serde_json::from_value(json!({
        "kind":"snapshot","snapshot":{"schemaVersion":1,"snapshotSequence":1,"threads":threads,
        "projects":[project(if environment.0 == "local" { "Alpha" } else { "Beta" })],"archivedThreads":[]}
    })).expect("canonical snapshot")],
    );
}

#[component]
fn ListFixture() -> impl IntoElement {
    t3_ui::theme::install(&Default::default());
    let store = ClientStore::default();
    let rows = (0..1200)
        .map(|i| thread(&format!("thread-{i:04}"), &format!("Row {i:04}"), "Alpha"))
        .collect();
    install(&store, "local", rows);
    install(
        &store,
        "remote",
        vec![thread("thread-0000", "Remote row", "Beta")],
    );
    let entries = Rc::new(RefCell::new(
        ["local", "remote"]
            .map(|id| EnvironmentEntry {
                id: EnvironmentId(id.into()),
                label: id.into(),
                routes: Vec::new(),
                damaged: false,
                state: ConnectionState {
                    phase: Phase::Connected,
                    ..Default::default()
                },
            })
            .to_vec(),
    ));
    let (sender, receiver) = futures::channel::mpsc::unbounded();
    let backend = Rc::new(FixtureBackend {
        entries: entries.clone(),
        receiver: RefCell::new(Some(receiver.boxed_local())),
    });
    provide_context(Rt::new(store.clone(), backend, Choice::Demo));
    let nav = Navigator::new(Route::Home);
    provide_context(nav);
    provide_context(Panels::new());
    let state = sidebar_state();
    let ids = ["local", "remote"].map(|id| EnvironmentId(id.into()));
    view()
        .w_full()
        .h_full()
        .child(view().flex_1().min_h(px(0.0)).child(sidebar()))
        .child(text(move || format!("route:{}", nav.top().path())))
        .child(text(move || {
            format!(
                "new-projects:{}",
                state.with(|state| state
                    .new_thread_projects
                    .iter()
                    .map(|key| format!("{}:{}", key.environment.0, key.project.0))
                    .collect::<Vec<_>>()
                    .join(","))
            )
        }))
        .child(
            nsh_base::button()
                .accessibility_label("Disconnect")
                .child(text("Disconnect"))
                .on_press(move || {
                    for id in &ids {
                        let generation = store
                            .snapshot()
                            .environments
                            .get(id)
                            .expect("environment")
                            .session;
                        store.disconnect(id, generation);
                    }
                    for entry in entries.borrow_mut().iter_mut() {
                        entry.state.phase = Phase::Available;
                    }
                    sender.unbounded_send(()).expect("notify runtime");
                }),
        )
}

fn fixture(window: (f32, f32)) -> Headless {
    Headless::start(EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(window.0), px(window.1)),
        ..EngineConfig::new(Root::of::<ListFixture>())
    })
    .expect("list fixture")
}

#[test]
fn long_lists_recycle_rows_and_search_opens_the_correct_environment() {
    for window in [DESKTOP, PHONE] {
        let mut app = fixture(window);
        app.wait_for("id:sidebar-threads").expect("production list");
        let mounted = app
            .screen()
            .count("id:sidebar-row-card")
            .expect("row count");
        assert!(
            mounted > 0 && mounted < 80,
            "mount only a viewport, got {mounted}"
        );
        app.scroll("id:sidebar-threads", px(24_000.0))
            .expect("scroll long list");
        assert!(
            app.screen()
                .count("id:sidebar-row-card")
                .expect("row count")
                < 80
        );
        app.type_text("label:Search threads", "Row 1199")
            .expect("search offscreen row");
        app.wait_for("role:button[Row 1199, Alpha]")
            .expect("recycled result reads its own data");
        app.press("role:button[Row 1199, Alpha]")
            .expect("open local row");
        app.wait_for("text:route:/local/thread-1199")
            .expect("scoped local route");
        assert!(
            app.screen()
                .selected("role:button[Row 1199, Alpha]")
                .expect("selected row")
        );
        app.press("role:button[Clear thread search]")
            .expect("clear");
        app.type_text("label:Search threads", "Remote row")
            .expect("remote search");
        app.wait_for("role:button[Remote row, Beta]")
            .expect("remote match");
        app.press("role:button[Remote row, Beta]")
            .expect("open remote");
        app.wait_for("text:route:/remote/thread-0000")
            .expect("same raw id stays scoped");
        app.press("role:button[Disconnect]").expect("disconnect");
        assert!(
            app.screen().shows("Remote row"),
            "cached rows remain available offline"
        );
    }
}

#[test]
fn project_filter_controls_membership_and_the_new_thread_context_at_both_widths() {
    for window in [DESKTOP, PHONE] {
        let mut app = fixture(window);
        app.wait_for("id:sidebar-thread-header")
            .expect("mounted chrome");
        app.press("role:button[Filter threads by project]")
            .expect("scope menu");
        app.wait_for("role:menuitem[Beta]").expect("project option");
        app.press("role:menuitem[Beta]").expect("select project");
        app.wait_for("role:button[Remote row, Beta]")
            .expect("filtered remote member");
        assert!(!app.screen().shows("Row 0000"));
        app.press("role:button[New thread]").expect("new thread");
        app.wait_for("text:new-projects:remote:Beta")
            .expect("physical scope is retained for destination selection");
        app.press("role:button[Filter threads by project: Beta]")
            .expect("reopen");
        app.press("role:menuitem[All projects]")
            .expect("clear scope");
        assert!(
            app.screen()
                .count("id:sidebar-row-card")
                .expect("visible rows")
                > 1
        );
    }
}

#[test]
fn the_integrated_app_mounts_chrome_and_retains_sidebar_navigation() {
    for window in [DESKTOP, PHONE] {
        let mut app = start(window);
        pair(&mut app);
        app.wait_for("id:sidebar-chrome-header")
            .expect("header mounted once");
        assert_eq!(
            app.screen().count("label:Search threads").expect("search"),
            1
        );
        assert!(app.screen().shows("Rich composer: chips, IME and paste"));
        app.press("role:button[Build the shared Rust UI slice, t3code]")
            .expect("thread");
        app.wait_for("I added clamp next to sum and the tests pass.")
            .expect("real demo pipeline");
        if window == PHONE {
            app.press("role:button[Back]").expect("back");
            app.wait_for("id:sidebar-threads").expect("list restored");
        } else {
            let state = app
                .screen()
                .accessibility_state("role:button[Build the shared Rust UI slice, t3code]")
                .expect("active row");
            assert_eq!(state.current, Some(nsh_core::AccessibilityCurrent::Page));
            assert!(!state.selected);
        }
    }
}

#[cfg(target_os = "linux")]
struct SidebarDropFixture(std::path::PathBuf);

#[cfg(target_os = "linux")]
impl SidebarDropFixture {
    fn new(case: &str) -> Self {
        let temp = std::env::temp_dir().join(format!("t3-sidebar-{case}-{}", std::process::id()));
        std::fs::create_dir(&temp).expect("temporary drop root");
        Self(temp)
    }

    fn uri(&self) -> String {
        format!("file://{}", self.0.display())
    }
}

#[cfg(target_os = "linux")]
impl Drop for SidebarDropFixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).expect("remove temporary drop root");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn lane_33_sidebar_drop_shows_typescript_notices() {
    let _lock = LANE33_MOUNT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let temp = SidebarDropFixture::new("area-drop");
    let file = temp.0.join("note.txt");
    std::fs::write(&file, b"dropped note").expect("temporary drop file");
    let mut app = start(DESKTOP);
    pair(&mut app);
    let target = app
        .screen()
        .id("id:sidebar-folder-drop")
        .expect("sidebar drop area");
    app.engine().control().dispatch_event(
        target,
        nsh_core::EventKind::FileDragEnter,
        nsh_core::EventPayload::FileDrop(vec![temp.uri()]),
    );
    app.wait_for("Drop folders to add projects")
        .expect("native drop overlay");
    app.engine().control().dispatch_event(
        target,
        nsh_core::EventKind::FileDragLeave,
        nsh_core::EventPayload::None,
    );
    app.wait_for_gone("Drop folders to add projects", nsh_testing::WAIT)
        .expect("leave clears overlay");
    app.drop_files(
        "id:sidebar-folder-drop",
        vec![format!("file://{}", file.display())],
    )
    .expect("sidebar drop target");
    app.wait_for("Only folders can be added as projects")
        .expect("file notice");
    app.wait_for("Drop files on a thread to attach them.")
        .expect("file guidance");
    app.drop_files("id:sidebar-folder-drop", vec![temp.uri()])
        .expect("sidebar folder drop");
    app.wait_for("This computer's server is not connected yet")
        .expect("local server notice");
    app.wait_for("Try again when it connects.")
        .expect("local server guidance");
}

#[cfg(target_os = "linux")]
#[test]
fn lane_33_web_drop_notice_at_the_nsh_boundary() {
    let _lock = LANE33_MOUNT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let temp = SidebarDropFixture::new("web-drop");
    let mut app = crate::support::start_on_web(DESKTOP, "http://localhost:5181/?backend=demo");
    pair(&mut app);
    let target = app
        .screen()
        .id("id:sidebar-folder-drop")
        .expect("sidebar drop area");
    // This exercises the mounted adapter. NSH's web backend does not produce this event yet.
    app.engine().control().dispatch_event(
        target,
        nsh_core::EventKind::FileDrop,
        nsh_core::EventPayload::FileDrop(vec![temp.uri()]),
    );
    app.wait_for("Dropping folders needs the desktop app")
        .expect("desktop-only notice");
    app.wait_for("Browsers do not share folder paths. Use Add project to choose a folder.")
        .expect("Add project guidance");
}

static LANE33_MOUNT: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[component]
fn DraftAndBadgeFixture() -> impl IntoElement {
    use t3_client::{
        composition::{ClientRuntime, Spawner},
        testing::environment::FakeEnvironment,
        thread_views::composer::web_sessions,
    };
    use t3_ui::screens::sidebar::row::RowThreadActionsRuntime;

    t3_ui::theme::install(&Default::default());
    let store = ClientStore::default();
    let entries = ["local", "remote"].map(|id| {
        let environment = EnvironmentId(id.into());
        let generation = store.begin_session(environment.clone());
        let mut shared = project("T3");
        shared["repositoryIdentity"] = json!({"canonicalKey":"github.com/t3/code",
            "locator":{"source":"git-remote","remoteName":"origin","remoteUrl":"https://github.com/t3/code.git"}});
        let mut projects = vec![shared];
        if id == "local" {
            projects.push(project("Other project"));
        }
        store.apply_shell(&environment, generation, vec![serde_json::from_value(json!({
            "kind":"snapshot","snapshot":{"schemaVersion":1,"snapshotSequence":1,"threads":[],
            "projects":projects,"archivedThreads":[]}
        })).expect("shell")]);
        let mut config: Value = serde_json::from_str(
            include_str!("../../../../fixtures/samples/ServerConfig.jsonl").lines().next().expect("sample")
        ).expect("configuration");
        config["environment"]["environmentId"] = json!(id);
        config["environment"]["platform"]["machine"] = json!("cloud");
        store.set_config(&environment, generation, serde_json::from_value(config).expect("configuration"));
        let routes = if id == "local" { vec![t3_client::connection::Route {
            id: id.into(),
            environment: environment.clone(),
            mode: t3_client::connection::ConnectionMode::Local,
            http_base: "http://localhost:5573".into(),
            ws_base: "ws://localhost:5573".into(),
        }] } else { vec![] };
        EnvironmentEntry {
            id: environment,
            label: if id == "remote" { "Build VM" } else { "This computer" }.into(),
            routes,
            damaged: false,
            state: ConnectionState { phase: Phase::Connected, ..Default::default() },
        }
    }).to_vec();
    let backend = Rc::new(FixtureBackend {
        entries: Rc::new(RefCell::new(entries)),
        receiver: RefCell::new(Some(futures::stream::pending().boxed_local())),
    });
    provide_context(Rt::new(store.clone(), backend, Choice::Demo));
    let nav = Navigator::new(Route::Home);
    provide_context(nav);
    provide_context(Panels::new());
    let owner = Owner::current();
    let spawner: Spawner = Rc::new(move |future| {
        owner.run(|| {
            spawn(future);
        });
    });
    let server = FakeEnvironment::at_origin("local", "http://localhost:5173", spawner.clone());
    let client = ClientRuntime::new(
        server.platform(),
        store,
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let drafts = client.composer_drafts();
    let other_drafts = drafts.clone();
    provide_context(RowThreadActionsRuntime(Rc::new(client)));
    spawner(
        async move {
            drafts.load().await.expect("load draft document");
            drafts
                .update(|document| {
                    web_sessions::set_logical_project(
                        document,
                        "draft-project",
                        &t3_contracts::environment::ScopedProjectRef {
                            environment_id: EnvironmentId("local".into()),
                            project_id: t3_client::types::ProjectId("T3".into()),
                        },
                        "draft-one",
                        &json!({}),
                        "2026-11-13T10:00:00.000Z",
                        &Default::default(),
                    );
                    Ok(())
                })
                .expect("seed draft session");
            drafts
                .set_prompt_key("draft-one", "Draft prompt\nSecond line".into(), 0)
                .expect("seed draft content");
        }
        .boxed_local(),
    );
    view()
        .w_full()
        .h_full()
        .child(view().flex_1().min_h(px(0.0)).child(sidebar()))
        .child(
            nsh_base::button()
                .test_id("seed-other-draft")
                .on_press(move || {
                    other_drafts
                        .update(|document| {
                            web_sessions::set_logical_project(
                                document,
                                "other-project",
                                &t3_contracts::environment::ScopedProjectRef {
                                    environment_id: EnvironmentId("local".into()),
                                    project_id: t3_client::types::ProjectId("Other project".into()),
                                },
                                "draft-other",
                                &json!({}),
                                "2026-11-14T10:00:00.000Z",
                                &Default::default(),
                            );
                            Ok(())
                        })
                        .expect("seed out-of-scope session");
                    other_drafts
                        .set_prompt_key("draft-other", "Out-of-scope draft".into(), 0)
                        .expect("seed other prompt");
                })
                .child(text("Seed other draft")),
        )
        .child(text(move || format!("route:{}", nav.top().path())))
}

fn mount_draft_and_badge() -> Headless {
    let mut config = EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        ..EngineConfig::new(Root::of::<DraftAndBadgeFixture>())
    };
    config.environment.os = nsh_core::platform::Os::Linux;
    config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    Headless::start(config).expect("sidebar chrome fixture")
}

#[test]
fn lane_33_draft_block_discards_with_undo() {
    let _lock = LANE33_MOUNT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut app = mount_draft_and_badge();
    app.wait_for("id:sidebar-draft-row").expect("draft block");
    assert!(app.screen().shows("Draft prompt"));
    assert!(!app.screen().shows("Second line"));
    app.press("id:sidebar-draft-row").expect("open the draft");
    app.wait_for("text:route:/draft/draft-one")
        .expect("draft route");
    app.hover("id:sidebar-draft-row")
        .expect("show discard action");
    app.press("role:button[Discard draft]").expect("discard");
    app.wait_for_gone("id:sidebar-draft-row", nsh_testing::WAIT)
        .expect("removed row");
    app.wait_for("Discarded,").expect("TS compact confirmation");
    app.press("role:button[Undo]").expect("undo discard");
    app.wait_for("id:sidebar-draft-row").expect("restored row");
}

#[test]
fn lane_33_project_picker_shows_also_on_badge() {
    let _lock = LANE33_MOUNT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut app = mount_draft_and_badge();
    app.wait_for("role:button[Filter threads by project]")
        .expect("project picker");
    app.press("role:button[Filter threads by project]")
        .expect("open project picker");
    app.wait_for("role:image[Also on Build VM]")
        .expect("merged project environment badge");
}

#[test]
fn lane_33_draft_block_follows_the_mounted_project_filter() {
    let _lock = LANE33_MOUNT.lock().expect("mount lock");
    let mut app = mount_draft_and_badge();
    app.wait_for("Draft prompt").expect("initial draft");
    app.press("id:seed-other-draft")
        .expect("seed another project");
    app.wait_for("Out-of-scope draft")
        .expect("all-projects draft");
    app.press("role:button[Filter threads by project]")
        .expect("open project selector");
    app.press("role:menuitem[Other project]")
        .expect("scope to the other project");
    app.wait_for_gone("text:Draft prompt", nsh_testing::WAIT)
        .expect("excluded draft is removed by the mounted project filter");
    assert!(app.screen().shows("Out-of-scope draft"));
}

#[cfg(target_os = "linux")]
#[test]
fn lane_33_special_paths_report_the_typescript_folder_notices() {
    use std::os::unix::{ffi::OsStrExt, fs::symlink};
    let _lock = LANE33_MOUNT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let temp = SidebarDropFixture::new("special-drop");
    let fifo = temp.0.join("pipe");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo")
            .success()
    );
    let broken = temp.0.join("broken");
    let looping = temp.0.join("looping");
    let device = temp.0.join("device");
    symlink(temp.0.join("missing"), &broken).expect("broken link");
    symlink(&looping, &looping).expect("looping link");
    symlink("/dev/null", &device).expect("device link");
    let non_utf8 = temp.0.join(std::ffi::OsStr::from_bytes(b"bad-\xff-folder"));
    std::fs::create_dir(&non_utf8).expect("non-UTF-8 folder");

    let mut app = start(DESKTOP);
    pair(&mut app);
    app.drop_files(
        "id:sidebar-folder-drop",
        [fifo, broken, looping, device]
            .iter()
            .map(|path| format!("file://{}", path.display()))
            .collect(),
    )
    .expect("drop non-folders");
    app.wait_for("Only folders can be added as projects")
        .expect("notice for unusable files");
    app.wait_for("Drop files on a thread to attach them.")
        .expect("file guidance");
    app.drop_files(
        "id:sidebar-folder-drop",
        vec![format!("{}/bad-%FF-folder", temp.uri())],
    )
    .expect("drop unrepresentable folder");
    app.wait_for("Could not add \"bad-\u{fffd}-folder\"")
        .expect("notice for invalid folder path");
    app.wait_for("T3 Code could not read the folder's path.")
        .expect("folder guidance");
}
