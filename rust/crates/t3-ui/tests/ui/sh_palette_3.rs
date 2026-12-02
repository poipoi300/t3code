//! File/content search interactions from client projections, without fixture-supplied rows.

use crate::support::{DESKTOP, PHONE};
use futures::{
    StreamExt,
    channel::mpsc,
    stream::{self, LocalBoxStream},
};
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use t3_client::{
    types::{EnvironmentId, ThreadId, ThreadKey},
    view_logic::shell::palette_files::{
        ContentSearchView, FileSearchView, PaletteSearchClient, SearchOptions, SearchTarget,
    },
};
use t3_contracts::{
    base_schemas::TrimmedNonEmptyString,
    project::{ProjectContentMatch, ProjectEntry, ProjectEntryKind},
};
use t3_ui::{
    screens::palette::files::{
        PaletteSearchRuntime, project_content_search_dialog, project_file_picker,
    },
    theme::{self, ThemeChoice},
};

#[derive(Default)]
struct Queries {
    files: RefCell<Vec<(String, mpsc::UnboundedSender<FileSearchView>)>>,
    allowed: Cell<bool>,
    latest_options: RefCell<SearchOptions>,
}

fn target() -> SearchTarget {
    SearchTarget {
        thread: ThreadKey {
            environment: EnvironmentId("remote".into()),
            thread: ThreadId("thread".into()),
        },
        cwd: "/repo".into(),
        project_name: "Settings".into(),
    }
}

impl PaletteSearchClient for Queries {
    fn watch_target(&self) -> LocalBoxStream<'static, Option<SearchTarget>> {
        stream::once(async { Some(target()) })
            .chain(stream::pending())
            .boxed_local()
    }
    fn files(&self, _: SearchTarget, query: String) -> LocalBoxStream<'static, FileSearchView> {
        let (send, receive) = mpsc::unbounded();
        self.files.borrow_mut().push((query, send));
        receive.boxed_local()
    }
    fn contents(
        &self,
        _: SearchTarget,
        _: String,
        options: SearchOptions,
    ) -> LocalBoxStream<'static, ContentSearchView> {
        *self.latest_options.borrow_mut() = options;
        stream::once(async {
            ContentSearchView {
                can_read_files: true,
                has_query: true,
                matches: Rc::new(
                    ["a.ts", "b.ts", "a.ts"]
                        .into_iter()
                        .enumerate()
                        .map(|(index, path)| ProjectContentMatch {
                            path: TrimmedNonEmptyString(path.into()),
                            line_number: index as u64 + 1,
                            line_content: format!("literal 計画 {index}"),
                            match_ranges: vec![],
                        })
                        .collect(),
                ),
                ..Default::default()
            }
        })
        .chain(stream::pending())
        .boxed_local()
    }
    fn can_open(&self, _: &SearchTarget) -> bool {
        self.allowed.get()
    }
}

#[derive(Clone, PartialEq, Props)]
struct SearchFixtureProps {
    content: bool,
}

#[component]
fn SearchFixture(props: SearchFixtureProps) -> impl IntoElement {
    theme::install(&ThemeChoice::default());
    let queries = Rc::new(Queries::default());
    queries.allowed.set(true);
    let opened = signal(String::new());
    let opens = signal(0u32);
    provide_context(PaletteSearchRuntime {
        client: queries.clone(),
        open_file: Rc::new(move |target, path, line| {
            opens.update(|count| *count += 1);
            opened.set(format!(
                "opened:{}:{path}:{line:?}",
                target.thread.environment.0
            ))
        }),
    });
    let complete = queries.clone();
    let deny = queries.clone();
    let old = queries.clone();
    let error = queries.clone();
    let released = signal(false);
    view()
        .w_full()
        .h_full()
        .child(text(move || opened.get()))
        .child(text(move || format!("opens:{}", opens.get())))
        .child(text(move || format!("released:{}", released.get())))
        .child(text(move || {
            format!("case:{}", queries.latest_options.borrow().case_sensitive)
        }))
        .child(
            nsh_base::button()
                .accessibility_label(Some("Complete current query".into()))
                .on_press(move || {
                    if let Some((query, send)) = complete.files.borrow().last() {
                        send.unbounded_send(FileSearchView {
                            entries: Rc::new(vec![ProjectEntry {
                                path: TrimmedNonEmptyString("src/TestFlags.tsx".into()),
                                kind: ProjectEntryKind::File,
                                ignored: None,
                            }]),
                            matched_query: query.clone(),
                            ..Default::default()
                        })
                        .expect("current subscriber");
                    }
                })
                .child(text(String::from("Complete current query"))),
        )
        .child(
            nsh_base::button()
                .accessibility_label(Some("Complete old query".into()))
                .on_press(move || {
                    let files = old.files.borrow();
                    if let Some((_, send)) = files.first() {
                        released.set(send.unbounded_send(FileSearchView::default()).is_err());
                    }
                })
                .child(text(String::from("Complete old query"))),
        )
        .child(
            nsh_base::button()
                .accessibility_label(Some("Deny access".into()))
                .on_press(move || deny.allowed.set(false))
                .child(text(String::from("Deny access"))),
        )
        .child(
            nsh_base::button()
                .accessibility_label(Some("Fail query".into()))
                .on_press(move || {
                    if let Some((_, send)) = error.files.borrow().last() {
                        send.unbounded_send(FileSearchView {
                            error: Some("server detail: /repo".into()),
                            ..Default::default()
                        })
                        .expect("current subscriber");
                    }
                })
                .child(text(String::from("Fail query"))),
        )
        .child(view().h(px(350.0)).child(if props.content {
            project_content_search_dialog().into_element()
        } else {
            project_file_picker().into_element()
        }))
}

fn start(size_: (f32, f32), content: bool) -> Headless {
    let mut fixture = Registry::new();
    fixture.register::<SearchFixture>();
    let mut sets = t3_ui::registries();
    sets.push(fixture);
    Headless::start(EngineConfig {
        ui_sets: sets,
        viewport: size(px(size_.0), px(size_.1)),
        ..EngineConfig::new(Root::new::<SearchFixture>(move || SearchFixtureProps {
            content,
        }))
    })
    .expect("search fixture")
}

#[test]
fn replacing_a_file_query_drops_the_old_subscription_and_preserves_failure_details() {
    for size_ in [PHONE, DESKTOP] {
        let mut app = start(size_, false);
        app.wait_for("Indexing workspace files…")
            .expect("empty query pending");
        app.type_text("role:combobox[File picker]", "tsfl")
            .expect("new query");
        app.wait_for("Searching workspace files…")
            .expect("search pending");
        app.press("role:button[Complete old query]")
            .expect("late old reply");
        app.wait_for("text:released:true")
            .expect("old subscription cancelled");
        app.press("role:button[Complete current query]")
            .expect("server results");
        app.wait_for("src/TestFlags.tsx")
            .expect("file path is literal content");
        app.press("role:button[Fail query]")
            .expect("server failure");
        app.wait_for("text:server detail: /repo")
            .expect("exact server detail");
        app.type_text("role:combobox[File picker]", "")
            .expect("refocus the input after the fixture publishes its error");
        app.press_key("enter").expect("no stale execution");
        assert!(app.screen().shows("opens:0"));
    }
}

#[test]
fn file_activation_rechecks_access_and_dispatches_the_scoped_target() {
    for denied in [false, true] {
        let mut app = start(DESKTOP, false);
        app.wait_for("Indexing workspace files…")
            .expect("query subscribed");
        app.press("role:button[Complete current query]")
            .expect("result");
        app.wait_for("src/TestFlags.tsx").expect("file");
        if denied {
            app.press("role:button[Deny access]")
                .expect("revoke after rendering");
        }
        app.press("role:option[TestFlags.tsx]")
            .expect("activate file");
        if denied {
            assert!(app.screen().shows("opens:0"));
        } else {
            app.wait_for("text:opened:remote:src/TestFlags.tsx:None")
                .expect("file opened in remote thread");
        }
    }
}

#[test]
fn content_search_keeps_file_groups_and_opens_the_matching_line() {
    for size_ in [PHONE, DESKTOP] {
        let mut app = start(size_, true);
        app.wait_for("3 results in 2 files")
            .expect("client results");
        app.type_text("role:combobox[Search project contents]", "")
            .expect("focus the search input");
        app.press_key("down").expect("navigate to the second match");
        app.wait_for("role:button[b.ts:2]")
            .expect("list reveals the selected match");
        let active = app.screen().id("role:button[b.ts:2]").expect("match");
        let nodes = app.screen().layout_nodes();
        let viewport_node = nodes
            .iter()
            .find(|node| node.scroll.is_some())
            .expect("content viewport");
        let row_node = nodes
            .iter()
            .find(|node| node.id == active)
            .expect("selected match bounds");
        let mut content_node = row_node;
        while content_node.parent != viewport_node.id {
            content_node = nodes
                .iter()
                .find(|node| node.id == content_node.parent)
                .expect("match is inside the scrolling content");
        }
        let content = content_node.bounds;
        let viewport = viewport_node.bounds;
        assert!(
            viewport.size.height.0 > content.size.height.0,
            "Fill expands beyond short search results"
        );
        let row = row_node.bounds;
        assert!(row.origin.y.0 >= viewport.origin.y.0);
        assert!(row.origin.y.0 + row.size.height.0 <= viewport.origin.y.0 + viewport.size.height.0);
        app.press("role:button[b.ts:2]")
            .expect("select a concrete result");
        app.wait_for("text:opened:remote:b.ts:Some(2)")
            .expect("line and environment preserved");
        app.press("role:button[Deny access]").expect("revoke scope");
        app.press("role:button[b.ts:2]")
            .expect("attempt another result");
        assert!(app.screen().shows("opens:1"));
    }
}

#[component]
fn ParityWorkspace() -> impl IntoElement {
    use futures::FutureExt;
    use nsh_core::keymap::When;
    use serde_json::json;
    use t3_client::{ClientStore, composition::ClientRuntime, testing::environment::*};
    use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;
    use t3_ui::{
        app::{app_tree, provide_client_services},
        runtime::{Rt, host::Choice},
        screens::panel::{SurfaceContent, workspace_panel_host},
        state::nav::{Route, navigator},
    };

    let owner = Owner::current();
    let spawner: t3_client::composition::Spawner = Rc::new(move |future| {
        owner.run(|| {
            spawn(future);
        });
    });
    let server = FakeEnvironment::new("remote", spawner.clone());
    server.set_permissions(&[
        "orchestration:read",
        "orchestration:operate",
        "filesystem:read",
    ]);
    server.set_shell(shell(&[
        ("thread", "First parity thread"),
        ("second", "Second parity thread"),
    ]));
    server.set_thread(
        "thread",
        projection("thread", "First parity thread", json!([]), json!([])),
    );
    server.set_thread(
        "second",
        projection("second", "Second parity thread", json!([]), json!([])),
    );
    server.reply(
        "projects.searchEntries",
        Ok(json!({
            "entries": [{"path": "src/PickerParity.rs", "kind": "file"}], "truncated": false
        })),
    );
    server.reply(
        "projects.searchContents",
        Ok(json!({
            "matches": [{"path": "src/ContentParity.rs", "lineNumber": 17,
                         "lineContent": "let parity_needle = 1;", "matchRanges": []}],
            "truncated": false
        })),
    );
    let platform = server.platform();
    let clock = platform.fake.clone();
    on_key_with(
        "f10",
        KeyOptions {
            when: When::Always,
            ..Default::default()
        },
        move |_| clock.advance(120),
    );
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        platform,
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let pairing = client.pair(server.pairing());
    spawner(
        async move {
            pairing.await.expect("pair fixture environment");
        }
        .boxed_local(),
    );
    let key = target().thread;
    let runtime = Rt::new(store, Rc::new(client.clone()), Choice::Client);
    let probe = stored(None);
    let app = app_tree(runtime, Route::Thread(key.clone()), move || {
        provide_client_services(&client);
        let panel = workspace_panel_host().panel(key);
        let nav = navigator();
        let status = computed(move || {
            let Route::Thread(key) = nav.top() else {
                return String::new();
            };
            panel.with(
                |panel| match panel.active().map(|surface| &surface.content) {
                    Some(SurfaceContent::File {
                        relative_path,
                        reveal_line,
                        ..
                    }) => {
                        format!("Active file {relative_path} line {reveal_line:?}")
                    }
                    _ => format!("Active thread {}", key.thread.0),
                },
            )
        });
        probe.with(|slot| *slot = Some(status));
    });
    let status = probe.with(|slot| slot.expect("workspace probe"));
    view()
        .w_full()
        .h_full()
        .child(app)
        .child(text(move || status.get()))
}

fn start_parity_workspace(window: (f32, f32)) -> Headless {
    let mut fixture = Registry::new();
    fixture.register::<ParityWorkspace>();
    let mut sets = t3_ui::registries();
    sets.push(fixture);
    let mut config = EngineConfig {
        ui_sets: sets,
        viewport: size(px(window.0), px(window.1)),
        ..EngineConfig::new(Root::of::<ParityWorkspace>())
    };
    if window == DESKTOP {
        config.environment.os = nsh_core::platform::Os::Linux;
        config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    }
    let mut app = Headless::start(config).expect("workspace starts");
    app.wait_for("First parity thread")
        .expect("paired thread renders");
    app
}

fn select_thread_through_palette(window: (f32, f32)) {
    let mut app = start_parity_workspace(window);
    app.press_key("mod+k").expect("open command palette");
    app.type_text("role:combobox[Command palette]", "second parity thread")
        .expect("filter the catalogue");
    app.wait_for("role:option[Second parity thread]")
        .expect("matching thread is selectable");
    app.press("role:option[Second parity thread]")
        .expect("open thread from catalogue");
    app.wait_for("Active thread second")
        .expect("thread route changes");
}

fn pick_file_through_palette(window: (f32, f32)) {
    let mut app = start_parity_workspace(window);
    app.press_key("mod+p").expect("open file picker");
    app.wait_for("Indexing workspace files…")
        .expect("picker observes the active project");
    app.press_key("f10")
        .expect("advance the fake debounce clock");
    app.wait_for("role:option[PickerParity.rs]")
        .expect("file from the project search RPC");
    app.press("role:option[PickerParity.rs]")
        .expect("select file");
    app.wait_for("Active file src/PickerParity.rs line None")
        .expect("workspace opens the exact file");
    app.wait_for("id:file-preview-panel")
        .expect("the registered Files surface renders the selection");
}

fn search_contents_through_palette(window: (f32, f32)) {
    let mut app = start_parity_workspace(window);
    app.press_key("mod+shift+f")
        .expect("open project content search");
    app.wait_for("Type to search across your project.")
        .expect("content search observes the active project");
    app.type_text("role:combobox[Search project contents]", "parity_needle")
        .expect("search contents");
    app.press_key("f10")
        .expect("advance the fake debounce clock");
    app.wait_for("role:button[src/ContentParity.rs:17]")
        .expect("match from the content search RPC");
    app.press("role:button[src/ContentParity.rs:17]")
        .expect("open match");
    app.wait_for("Active file src/ContentParity.rs line Some(17)")
        .expect("workspace opens the match at its line");
    app.wait_for("id:file-preview-panel")
        .expect("the registered Files surface renders the selection");
}

#[test]
fn parity_catalogue_desktop() {
    select_thread_through_palette(DESKTOP);
}
#[test]
fn parity_catalogue_phone() {
    select_thread_through_palette(PHONE);
}
#[test]
fn parity_file_picker_desktop() {
    pick_file_through_palette(DESKTOP);
}
#[test]
fn parity_file_picker_phone() {
    pick_file_through_palette(PHONE);
}
#[test]
fn parity_content_search_desktop() {
    search_contents_through_palette(DESKTOP);
}
#[test]
fn parity_content_search_phone() {
    search_contents_through_palette(PHONE);
}

static ADD_PROJECT_PALETTE_FIXTURE: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn palette_add_project_keeps_the_workspace_and_supports_back_and_escape() {
    let _fixture = ADD_PROJECT_PALETTE_FIXTURE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut app = start_parity_workspace(DESKTOP);
    app.press_key("mod+k").expect("open palette");
    app.type_text("role:combobox[Command palette]", ">add project")
        .expect("find add project");
    app.press("role:option[Add project]")
        .expect("enter the add project flow");
    app.wait_for("Local folder").expect("source selection");
    assert!(app.screen().shows("Active thread thread"));
    app.type_text("label:Command palette", "git url")
        .expect("filter the sources");
    assert!(
        !app.screen()
            .matches("role:button[Local folder]")
            .expect("folder selector")
    );
    app.press_key("enter")
        .expect("choose the only matching source");
    app.wait_for("role:button[Continue]")
        .expect("repository step");
    app.press_key("backspace")
        .expect("back from the empty repository step");
    app.wait_for("Git URL").expect("source selection restored");
    app.press_key("enter").expect("select Git URL again");
    app.wait_for("role:button[Continue]")
        .expect("repository step");
    app.type_text("label:Command palette", "https://localhost/team/repo.git")
        .expect("type a localhost URL");
    app.press_key("enter").expect("confirm repository");
    app.wait_for("Repository")
        .expect("clone destination summary");
    assert!(
        app.screen()
            .input_text("label:Command palette")
            .expect("destination input")
            .is_some_and(|path| path.ends_with("/repo"))
    );
    app.press("role:button[Back]")
        .expect("back from confirmation");
    app.wait_for("Git URL")
        .expect("back returns to the source step");
    assert!(
        !app.screen()
            .matches("role:button[Continue]")
            .expect("repository selector")
    );
    app.press_key("escape").expect("close the repository flow");
    app.wait_for_gone("label:Command palette", std::time::Duration::from_secs(5))
        .expect("close");
    app.press_key("mod+k").expect("reopen the palette");
    app.type_text("role:combobox[Command palette]", ">add project")
        .expect("find add project");
    app.press("role:option[Add project]")
        .expect("enter sources");
    app.press("role:button[Local folder]")
        .expect("enter the folder stage");
    app.wait_for("role:button[Add]")
        .expect("folder submission available");

    app.press_key("escape").expect("cancel add project");
    app.wait_for_gone("label:Command palette", std::time::Duration::from_secs(5))
        .expect("palette leaves after Escape");
    assert!(app.screen().shows("Active thread thread"));
}

#[component]
fn CloneWorkspace() -> impl IntoElement {
    use futures::FutureExt;
    use nsh_core::keymap::When;
    use serde_json::json;
    use t3_client::{ClientStore, composition::ClientRuntime, testing::environment::*};
    use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;
    use t3_ui::{
        app::{app_tree, provide_client_services},
        runtime::{Rt, host::Choice},
        state::nav::{Route, SettingsPage, navigator},
    };

    let owner = Owner::current();
    let spawner: t3_client::composition::Spawner = Rc::new(move |future| {
        owner.run(|| {
            spawn(future);
        });
    });
    let source = FakeEnvironment::at_origin("source", "https://127.0.0.1", spawner.clone());
    source.set_label("Source");
    source.edit_config(|config| {
        config["environment"]["capabilities"]["ignoredFileListing"] = json!(false)
    });
    source.set_permissions(&["orchestration:read", "filesystem:read"]);
    let target = FakeEnvironment::at_origin("target", "https://localhost", spawner.clone());
    target.set_label("Destination");
    target.register(
        "subscribeProjectClones",
        t3_client::testing::CallKind::Stream,
    );
    target.set_permissions(&[
        "orchestration:read",
        "orchestration:operate",
        "source-control:write",
    ]);
    let offline = FakeEnvironment::at_origin("read-only", "https://127.0.0.2", spawner.clone());
    offline.set_label("Read only");
    offline.set_permissions(&["orchestration:read"]);
    target.set_shell(json!({"schemaVersion":1,"snapshotSequence":1,"threads":[],"archivedThreads":[],"projects":[]}));
    offline.set_shell(json!({"schemaVersion":1,"snapshotSequence":1,"threads":[],"archivedThreads":[],"projects":[]}));
    let mut projects = shell(&[("thread", "Source thread")]);
    projects["projects"][0]["repositoryIdentity"] = json!({
        "canonicalKey":"localhost/team/repo",
        "locator":{"source":"git-remote","remoteName":"origin","remoteUrl":"https://localhost/team/repo.git"},
        "rootPath":"/workspace/project",
        "displayName":"team/repo"
    });
    source.set_shell(projects);
    source.set_thread(
        "thread",
        projection("thread", "Source thread", json!([]), json!([])),
    );
    let stream = target.stream_updates("subscribeProjectClones");
    let mut clone = json!({
        "projectId":"background","remoteUrl":"https://localhost/team/background.git",
        "destinationPath":"/projects/background","repository":null,"phase":"running",
        "stage":"receiving","percent":40,"detail":"1 MiB/s","error":null,
        "startedAt":"2026-01-01T00:00:00.000Z","endedAt":null,"sequence":1
    });
    let progress = clone.clone();
    let advance = stream.clone();
    on_key_with(
        "f6",
        KeyOptions {
            when: When::Always,
            ..Default::default()
        },
        move |_| {
            advance
                .unbounded_send(json!([progress.clone()]))
                .expect("clone feed");
        },
    );
    clone["phase"] = json!("failed");
    clone["error"] = json!("Local fixture stopped");
    clone["sequence"] = json!(2);
    on_key_with(
        "f7",
        KeyOptions {
            when: When::Always,
            ..Default::default()
        },
        move |_| {
            stream
                .unbounded_send(json!([clone.clone()]))
                .expect("clone feed");
        },
    );
    let prepare = target.clone();
    on_key_with(
        "f8",
        KeyOptions {
            when: When::Always,
            ..Default::default()
        },
        move |_| {
            prepare.disconnect_sockets();
        },
    );
    let store = ClientStore::default();
    let platform = source
        .platform()
        .with_environment(&target)
        .with_environment(&offline);
    let client = ClientRuntime::new(
        platform,
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let pairing = client.clone();
    spawner(
        async move {
            for input in [source.pairing(), target.pairing(), offline.pairing()] {
                pairing.pair(input).await.expect("pair localhost fake");
            }
        }
        .boxed_local(),
    );
    let runtime = Rt::new(store, Rc::new(client.clone()), Choice::Client);
    let ready = signal(false);
    let monitor = client.clone();
    spawner(
        async move {
            let source = t3_client::workspace::ProjectKey {
                environment: EnvironmentId("source".into()),
                project: "project".into(),
            };
            let mut changes = monitor.store().subscribe();
            while changes.next().await.is_some() {
                if !t3_client::navigation::add_project_to_machine::machine_targets(
                    &monitor, &source,
                )
                .is_empty()
                {
                    ready.set(true);
                    break;
                }
            }
        }
        .boxed_local(),
    );
    let app = app_tree(
        runtime,
        Route::Thread(ThreadKey {
            environment: EnvironmentId("source".into()),
            thread: ThreadId("thread".into()),
        }),
        move || {
            provide_client_services(&client);
            on_key_with(
                "f4",
                KeyOptions {
                    when: When::Always,
                    ..Default::default()
                },
                move |_| {
                    t3_ui::screens::add_project_to_machine::open(
                        t3_client::workspace::ProjectKey {
                            environment: EnvironmentId("source".into()),
                            project: "project".into(),
                        },
                        None,
                    )
                },
            );
            let nav = navigator();
            on_key_with(
                "f9",
                KeyOptions {
                    when: When::Always,
                    ..Default::default()
                },
                move |_| {
                    nav.open(Route::Settings(SettingsPage::General));
                },
            );
        },
    );
    view().w_full().h_full().child(app).child(text(move || {
        if ready.get() {
            "Transfer target ready"
        } else {
            ""
        }
    }))
}

fn start_clone_workspace() -> Headless {
    let mut fixture = Registry::new();
    fixture.register::<CloneWorkspace>();
    let mut sets = t3_ui::registries();
    sets.push(fixture);
    let mut config = EngineConfig {
        ui_sets: sets,
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        ..EngineConfig::new(Root::of::<CloneWorkspace>())
    };
    config.environment.os = nsh_core::platform::Os::Linux;
    config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    let mut app = Headless::start(config).expect("clone workspace");
    app.wait_for("Source thread")
        .expect("source environment paired");
    app
}

#[test]
fn project_clone_toast_follows_subscription_updates_across_settings_navigation() {
    let _fixture = ADD_PROJECT_PALETTE_FIXTURE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut app = start_clone_workspace();
    app.press_key("f6").expect("publish receiving frame");
    app.wait_for("Cloning background")
        .expect("global progress toast");
    app.wait_for("Receiving objects · 40% · 1 MiB/s")
        .expect("full progress summary");
    app.press_key("f9").expect("navigate to settings");
    app.wait_for("Cloning background")
        .expect("progress survives route change");
    app.press_key("f7").expect("publish failure frame");
    app.wait_for("Failed to clone background")
        .expect("failure replaces progress");
    app.wait_for("Local fixture stopped")
        .expect("failure detail");
    assert!(!app.screen().shows("Cloning background"));
    app.wait_for("role:button[Retry]").expect("retry action");
    app.wait_for("role:button[Remove project]")
        .expect("remove action");
}

#[test]
fn machine_dialog_offers_only_reachable_targets_and_refuses_a_disconnected_selection() {
    let _fixture = ADD_PROJECT_PALETTE_FIXTURE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut app = start_clone_workspace();
    app.wait_for("Transfer target ready")
        .expect("connected target ready");
    app.press_key("f4").expect("open the machine dialog");
    app.wait_for("Clone to Destination")
        .expect("writable target");
    assert!(
        !app.screen()
            .matches("label:Machine to add the project to")
            .expect("machine selector")
    );
    app.press("role:button[SSH]")
        .expect("change clone protocol");
    app.wait_for("git@localhost:team/repo.git")
        .expect("SSH URL");
    app.press_key("f8").expect("disconnect this target");
    app.wait_for("Connection or selection changed. Review and try again.")
        .expect("stale selection");
    app.press("role:button[Cancel]").expect("dismiss transfer");
    assert!(
        !app.screen()
            .matches("id:add-project-to-machine-dialog")
            .expect("dialog selector")
    );
}
