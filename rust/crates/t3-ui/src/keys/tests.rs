use std::rc::Rc;

use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::json;
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    testing::{CallKind, environment::FakeEnvironment},
    types::{EnvironmentId, ThreadId, ThreadKey},
    view_logic::shell::keybindings::{KeyEvent as ShortcutEvent, Modifiers},
};
use t3_contracts::{
    orchestration_v2::OrchestrationV2CreationSource,
    rpc::{RpcMethod, WsShellOpenInEditorRpc, WsSubscribeServerConfigRpc},
};

use crate::{
    i18n::Text,
    keys::bindings::{DispatchEvent, bindings_host},
    runtime::{Rt, demo::DemoBackend, host::Choice, tasks::TaskOwner},
    screens::{
        palette::{OpenDetail, command_palette, open_command_palette, palette_controller},
        panel::{
            Action, PanelRegistry, right_panel_tabs, workspace_panel_history, workspace_panel_host,
        },
        preview::pane::registration,
    },
    state::{
        nav::{Navigator, Route},
        panels::Panels,
        url::{Location, UrlClient, UrlRequest, UrlSnapshot, UrlState},
    },
    ui::toast::{Position, toast_provider},
};

#[component]
fn ReopenProbe() -> impl IntoElement {
    render_reopen_probe(None)
}

struct RejectedNavigation;

impl UrlClient for RejectedNavigation {
    fn watch(&self) -> futures::stream::LocalBoxStream<'static, UrlSnapshot> {
        Box::pin(futures::stream::pending())
    }

    fn navigate(
        &self,
        _request: UrlRequest,
    ) -> futures::future::LocalBoxFuture<'static, Result<(), Text>> {
        Box::pin(async { Err(Text::content("The route was rejected")) })
    }
}

struct PendingReopenNavigation(Signal<Option<usize>>, Signal<bool>);

impl UrlClient for PendingReopenNavigation {
    fn watch(&self) -> futures::stream::LocalBoxStream<'static, UrlSnapshot> {
        Box::pin(futures::stream::pending())
    }

    fn navigate(
        &self,
        request: UrlRequest,
    ) -> futures::future::LocalBoxFuture<'static, Result<(), Text>> {
        if request == UrlRequest::Push("/usage".into()) {
            self.1.set(true);
            Box::pin(async { Ok(()) })
        } else {
            let entries = workspace_panel_history().with_untracked(|history| history.entries.len());
            self.0.set(Some(entries));
            Box::pin(futures::future::pending())
        }
    }
}

#[component]
fn ReopenRejectedProbe() -> impl IntoElement {
    toast_provider(
        render_reopen_probe(Some(Rc::new(RejectedNavigation))),
        Position::TopRight,
    )
}

#[component]
fn ReopenSupersededProbe() -> impl IntoElement {
    let started = signal(None);
    let superseded = signal(false);
    let url = Rc::new(PendingReopenNavigation(started, superseded));
    toast_provider(
        view()
            .child(render_reopen_probe(Some(url)))
            .child(text(move || match started.get() {
                Some(entries) => format!("Reopen pending, {entries} closed entries"),
                None => String::new(),
            }))
            .child(when(
                move || superseded.get(),
                || text(SharedString::from("Later navigation started")),
            )),
        Position::TopRight,
    )
}

fn render_reopen_probe(url_client: Option<Rc<dyn UrlClient>>) -> impl IntoElement {
    let store = ClientStore::default();
    provide_context(Rt::new(
        store.clone(),
        Rc::new(DemoBackend::new(store)),
        Choice::Demo,
    ));
    let nav = Navigator::new(Route::Home);
    provide_context(nav);
    if let Some(url_client) = url_client {
        let urls = UrlState::install(Location::parse("/"), nav, url_client);
        on_key("f8", move |_| {
            urls.request(UrlRequest::Push("/usage".into()))
        });
    }
    let host = workspace_panel_host();
    let key = ThreadKey {
        environment: EnvironmentId("pull-requests-panel".into()),
        thread: ThreadId("pull-requests-panel".into()),
    };
    host.apply(&key, Action::Open("files".into()));
    host.apply(&key, Action::Open("diff".into()));
    host.apply(&key, Action::CloseAll);
    let panel = host.panel(key);
    let keys = super::install(Panels::new(), signal(None));
    on_key("f6", move |_| {
        let mut event = DispatchEvent {
            key: ShortcutEvent {
                key: "t".into(),
                modifiers: Modifiers {
                    ctrl: !apple_keys(),
                    meta: apple_keys(),
                    shift: true,
                    ..Default::default()
                },
                event_type: Some("keydown".into()),
                repeat: true,
                ..Default::default()
            },
            default_prevented: false,
            propagation_stopped: false,
            inside_confirmation: false,
        };
        assert!(keys.dispatch(&mut event));
    });
    view()
        .child(bindings_host(keys))
        .child(text(move || format!("{:?}", nav.top())))
        .child(text(move || {
            panel.with(|p| p.selected().map_or("empty", |s| s.kind()).to_owned())
        }))
}

#[test]
fn reopen_shortcut_restores_the_active_tab_first_and_resumes_its_route() {
    let mut ui_sets = crate::registries();
    let mut fixtures = Registry::new();
    fixtures.register::<ReopenProbe>();
    ui_sets.push(fixtures);
    let mut app = Headless::start(EngineConfig {
        ui_sets,
        ..EngineConfig::new(Root::of::<ReopenProbe>())
    })
    .unwrap();
    app.first_render().unwrap();
    assert!(app.screen().shows("Home"));
    app.press_key("mod+shift+t").unwrap();
    assert!(app.screen().shows("PullRequests"));
    assert!(app.screen().shows("diff"));
}

#[test]
fn a_held_reopen_shortcut_does_not_restore_a_view() {
    let mut ui_sets = crate::registries();
    let mut fixtures = Registry::new();
    fixtures.register::<ReopenProbe>();
    ui_sets.push(fixtures);
    let mut app = Headless::start(EngineConfig {
        ui_sets,
        ..EngineConfig::new(Root::of::<ReopenProbe>())
    })
    .unwrap();
    app.first_render().unwrap();
    // The driver sends a complete keystroke, so inject its repeated keydown into the mounted dispatcher.
    app.press_key("f6").unwrap();
    assert!(app.screen().shows("Home"));
    app.press_key("mod+shift+t").unwrap();
    app.wait_for("text:PullRequests").unwrap();
}

#[component]
fn PaletteReopenProbe() -> impl IntoElement {
    crate::theme::install(&Default::default());
    let content = render_reopen_probe(None);
    let palette = palette_controller();
    on_key("f7", move |_| open_command_palette(OpenDetail::default()));
    on_key("f8", move |_| palette.close());
    command_palette(view().child(content).child(when(
        move || !palette.is_open(),
        || text(SharedString::from("Palette closed")),
    )))
}

#[test]
fn reopening_is_blocked_while_the_command_palette_is_open() {
    let mut ui_sets = crate::registries();
    let mut fixtures = Registry::new();
    fixtures.register::<PaletteReopenProbe>();
    ui_sets.push(fixtures);
    let mut app = Headless::start(EngineConfig {
        ui_sets,
        ..EngineConfig::new(Root::of::<PaletteReopenProbe>())
    })
    .unwrap();
    app.first_render().unwrap();
    app.press_key("f7").unwrap();
    app.wait_for("id:command-palette").unwrap();
    app.press_key("mod+shift+t").unwrap();
    app.press_key("f8").unwrap();
    app.wait_for("text:Palette closed").unwrap();
    assert!(app.screen().shows("Home"));
    app.press_key("mod+shift+t").unwrap();
    app.wait_for("text:PullRequests").unwrap();
}

#[component]
fn HydratingReopenProbe() -> impl IntoElement {
    use t3_client::{platform::StorageKey, view_logic::shell::closed_views::STORAGE_KEY};

    let store = ClientStore::default();
    let tasks = TaskOwner::here();
    let run: Spawner = Rc::new(move |future| tasks.spawn(future));
    let server = FakeEnvironment::new("history", run.clone());
    let key = StorageKey::new("preferences", None, STORAGE_KEY);
    let load = stored(Some(server.defer_read(key)));
    let client = ClientRuntime::new(
        server.platform(),
        store.clone(),
        OrchestrationV2CreationSource::Web,
        run,
    );
    let runtime = Rt::new(store, Rc::new(client.clone()), Choice::Client);
    let nav = Navigator::new(Route::Home);
    provide_context(runtime);
    provide_context(nav);
    let thread = ThreadKey {
        environment: EnvironmentId("pull-requests-panel".into()),
        thread: ThreadId("pull-requests-panel".into()),
    };
    let host = workspace_panel_host();
    host.apply(&thread, Action::Open("device".into()));
    host.apply(&thread, Action::Open("diff".into()));
    host.apply(&thread, Action::CloseAll);
    let history = workspace_panel_history();
    let keys = super::bindings::Keybindings::attach(
        runtime.store.store(),
        runtime.environments_signal(),
        signal(None),
    );
    super::reopen::install(keys, nav, runtime, Some((client, server.platform())));
    on_key("f7", move |_| {
        let record = json!({"version": 2, "state": {"entries": [{
            "id": "saved", "kind": "panel-tab",
            "threadRef": {"environmentId": "pull-requests-panel", "threadId": "pull-requests-panel"},
            "surface": {"id": "pull-requests", "kind": "pull-requests"}
        }]}});
        load.with(Option::take)
            .unwrap()
            .send(Some(serde_json::to_vec(&record).unwrap()))
            .unwrap();
    });
    view()
        .child(bindings_host(keys))
        .child(text(move || format!("{:?}", nav.top())))
        .child(text(move || {
            history.with(|history| {
                use t3_client::view_logic::shell::closed_views::ClosedView;
                let views = history
                    .entries
                    .iter()
                    .filter_map(|entry| match &entry.view {
                        ClosedView::PanelTab { surface, .. } => Some(surface.kind()),
                        ClosedView::Browser { .. } => None,
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("Closed tabs: {views}")
            })
        }))
}

#[test]
fn reopening_waits_for_the_saved_history_to_load() {
    let mut ui_sets = crate::registries();
    let mut fixtures = Registry::new();
    fixtures.register::<HydratingReopenProbe>();
    ui_sets.push(fixtures);
    let mut app = Headless::start(EngineConfig {
        ui_sets,
        ..EngineConfig::new(Root::of::<HydratingReopenProbe>())
    })
    .unwrap();
    app.first_render().unwrap();
    app.wait_for("text:Closed tabs: diff, device").unwrap();
    app.press_key("mod+shift+t").unwrap();
    assert!(app.screen().shows("Home"));
    app.press_key("f7").unwrap();
    app.wait_for("text:Closed tabs: diff, device, pull-requests")
        .unwrap();
    app.press_key("mod+shift+t").unwrap();
    app.wait_for("text:PullRequests").unwrap();
}

#[test]
fn reopen_rejected_navigation_shows_its_own_error() {
    let mut ui_sets = crate::registries();
    let mut fixtures = Registry::new();
    fixtures.register::<ReopenRejectedProbe>();
    ui_sets.push(fixtures);
    let mut app = Headless::start(EngineConfig {
        ui_sets,
        ..EngineConfig::new(Root::of::<ReopenRejectedProbe>())
    })
    .unwrap();
    app.first_render().unwrap();
    app.press_key("mod+shift+t").unwrap();
    app.wait_for("text:Could not reopen view").unwrap();
    assert!(app.screen().shows("The route was rejected"));
    assert!(app.screen().shows("Home"));
}

#[test]
fn reopen_superseded_navigation_is_silent_and_releases_the_queue() {
    let mut ui_sets = crate::registries();
    let mut fixtures = Registry::new();
    fixtures.register::<ReopenSupersededProbe>();
    ui_sets.push(fixtures);
    let mut app = Headless::start(EngineConfig {
        ui_sets,
        ..EngineConfig::new(Root::of::<ReopenSupersededProbe>())
    })
    .unwrap();
    app.first_render().unwrap();
    app.press_key("mod+shift+t").unwrap();
    app.wait_for("text:Reopen pending, 1 closed entries")
        .unwrap();
    app.press_key("f8").unwrap();
    app.wait_for("text:Later navigation started").unwrap();
    assert!(!app.screen().shows("Could not reopen view"));
}

#[component]
fn BrowserHistoryProbe() -> impl IntoElement {
    crate::theme::install(&Default::default());
    let tasks = TaskOwner::here();
    let run: Spawner = Rc::new(move |future| tasks.spawn(future));
    let server = FakeEnvironment::new("browser-host", run.clone());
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
    let snapshot = json!({
        "threadId": "thread", "tabId": "remember-me", "runtime": "server",
        "updatedAt": "2026-12-03T00:00:00Z", "canGoBack": false, "canGoForward": false,
        "navStatus": {"_tag": "Success", "url": "https://browser.test/", "title": "Page"}
    });
    server.reply(
        "preview.list",
        Ok(json!({
            "sessions": [snapshot], "serverEpoch": "test", "revision": 1
        })),
    );
    server.reply(
        "preview.close",
        Err(json!({
            "_tag": "PreviewControlRequiredError", "tabId": "remember-me"
        })),
    );
    server.reply("preview.close", Ok(json!(null)));
    server.reply(
        "preview.open",
        Err(json!({
            "_tag": "PreviewInvalidUrlError", "inputLength": 21, "reason": "parse", "cause": null
        })),
    );
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        server.platform(),
        store.clone(),
        OrchestrationV2CreationSource::Web,
        run,
    );
    let runtime = Rt::new(store, Rc::new(client.clone()), Choice::Client);
    let nav = Navigator::new(Route::Home);
    provide_context(runtime);
    provide_context(nav);
    let host = workspace_panel_host();
    let registry = PanelRegistry::new(vec![registration(&client, host)]);
    let key = ThreadKey {
        environment: EnvironmentId("browser-host".into()),
        thread: ThreadId("thread".into()),
    };
    let pr = ThreadKey {
        environment: EnvironmentId("pull-requests-panel".into()),
        thread: ThreadId("pull-requests-panel".into()),
    };
    host.apply(&pr, Action::Open("diff".into()));
    host.apply(&pr, Action::CloseAll);
    host.apply(&key, Action::OpenBrowser(None));
    let history = workspace_panel_history();
    let keys = super::bindings::Keybindings::attach(
        runtime.store.store(),
        runtime.environments_signal(),
        signal(None),
    );
    super::reopen::install(
        keys,
        nav,
        runtime,
        Some((client.clone(), server.platform())),
    );
    crate::runtime::tasks::watch(async move {
        client.pair(server.pairing()).await.unwrap();
    });
    let ready = runtime.store.shell(key.environment.clone());
    toast_provider(
        view()
            .w_full()
            .h_full()
            .child(bindings_host(keys))
            .child(text(move || {
                history.with(
                    |history| match history.entries.first().map(|entry| &entry.view) {
                        Some(t3_client::view_logic::shell::closed_views::ClosedView::Browser {
                            ..
                        }) => "Browser first",
                        _ => "Panel first",
                    },
                )
            }))
            .child(when(
                move || ready.with(Option::is_some),
                || text(SharedString::from("Shell ready")),
            ))
            .child(right_panel_tabs(host, key, registry, view())),
        Position::TopRight,
    )
}

#[test]
fn failed_close_keeps_history_and_failed_reopen_defers_without_toasting() {
    let mut ui_sets = crate::registries();
    let mut fixtures = Registry::new();
    fixtures.register::<BrowserHistoryProbe>();
    ui_sets.push(fixtures);
    let mut app = Headless::start(EngineConfig {
        ui_sets,
        viewport: size(px(900.0), px(600.0)),
        ..EngineConfig::new(Root::of::<BrowserHistoryProbe>())
    })
    .unwrap();
    app.wait_for("text:Shell ready").unwrap();
    app.wait_for("role:button[Close browser tab]").unwrap();
    app.press("role:button[Close Browser]").unwrap();
    app.wait_for("text:Unable to close browser").unwrap();
    assert!(app.screen().shows("Panel first"));

    app.press("role:button[Close browser tab]").unwrap();
    app.wait_for("text:Browser first").unwrap();
    app.press_key("mod+shift+t").unwrap();
    app.wait_for("text:Panel first").unwrap();
    assert!(!app.screen().shows("Could not reopen view"));
}

#[component]
fn KeybindingNoticeProbe() -> impl IntoElement {
    render_keybinding_notice_probe(true, &["vscode"])
}

#[component]
fn ReadOnlyKeybindingNoticeProbe() -> impl IntoElement {
    render_keybinding_notice_probe(false, &["vscode"])
}

#[component]
fn NoEditorKeybindingNoticeProbe() -> impl IntoElement {
    render_keybinding_notice_probe(true, &[])
}

fn render_keybinding_notice_probe(can_operate: bool, editors: &[&str]) -> impl IntoElement {
    let path = "/workspace/keybindings.json";
    let tasks = TaskOwner::here();
    let run: Spawner = Rc::new(move |future| tasks.spawn(future));
    let server = FakeEnvironment::new("keys", run.clone());
    let environment = EnvironmentId("keys".into());
    if !can_operate {
        server.set_permissions(&["orchestration:read"]);
    }
    server.edit_config(|config| {
        config["keybindings"] = json!([]);
        config["keybindingsConfigPath"] = json!(path);
        config["availableEditors"] = json!(editors);
    });
    let updates = server.stream_updates(WsSubscribeServerConfigRpc::TAG);
    let mut config: serde_json::Value = serde_json::from_str(
        include_str!("../../../../fixtures/samples/ServerConfig.jsonl")
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    config["environment"]["environmentId"] = json!("keys");
    config["keybindings"] = json!([]);
    config["issues"] = json!([]);
    config["keybindingsConfigPath"] = json!(path);
    config["availableEditors"] = json!(editors);
    updates
        .unbounded_send(json!({"version": 1, "type": "snapshot", "config": config}))
        .unwrap();
    server.register(WsShellOpenInEditorRpc::TAG, CallKind::Unary);
    server.reply(
        WsShellOpenInEditorRpc::TAG,
        Err(json!({"_tag": "ExternalLauncherCommandNotFoundError", "editor": "vscode", "command": "code"})),
    );
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        server.platform(),
        store.clone(),
        OrchestrationV2CreationSource::Web,
        run,
    );
    super::notices::install(
        client.clone(),
        server.platform(),
        signal(Some(environment.clone())),
        signal(vec![]),
    );
    let connected = signal(false);
    let checked = signal(false);
    let inspect = server.clone();
    on_key("f9", move |_| {
        let calls = inspect.calls(WsShellOpenInEditorRpc::TAG);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["cwd"], "/workspace/keybindings.json");
        assert_eq!(calls[0]["editor"], "vscode");
        checked.set(true);
    });
    crate::runtime::tasks::watch(async move {
        client.pair(server.pairing()).await.unwrap();
        let mut changes = store.subscribe();
        loop {
            if store
                .snapshot()
                .environments
                .get(&environment)
                .is_some_and(|env| env.config.is_some())
            {
                connected.set(true);
                break;
            }
            if futures::StreamExt::next(&mut changes).await.is_none() {
                break;
            }
        }
    });
    let send = stored(updates);
    toast_provider(
        view()
            .child(when(move || checked.get(), || text(SharedString::from("Editor request checked"))))
            .child(when(move || connected.get(), || text(SharedString::from("Config loaded"))))
            .child(nsh_base::button().test_id("reload-valid").on_press(move || {
                send.with(|send| send.unbounded_send(json!({
                    "version": 1, "type": "keybindingsUpdated", "payload": {"keybindings": [], "issues": []}
                })).unwrap());
            }).child(text(SharedString::from("Valid reload"))))
            .child(nsh_base::button().test_id("reload-invalid").on_press(move || {
                send.with(|send| send.unbounded_send(json!({
                    "version": 1, "type": "keybindingsUpdated", "payload": {
                        "keybindings": [],
                        "issues": [{"kind": "keybindings.malformed-config", "message": "Expected a keybinding array"}]
                    }
                })).unwrap());
            }).child(text(SharedString::from("Invalid reload")))),
        Position::TopRight,
    )
}

#[test]
fn unchanged_keybindings_reload_and_warning_uses_the_host_editor() {
    let mut ui_sets = crate::registries();
    let mut fixtures = Registry::new();
    fixtures.register::<KeybindingNoticeProbe>();
    ui_sets.push(fixtures);
    let mut app = Headless::start(EngineConfig {
        ui_sets,
        ..EngineConfig::new(Root::of::<KeybindingNoticeProbe>())
    })
    .unwrap();
    app.wait_for("text:Config loaded").unwrap();
    assert!(!app.screen().shows("Keybindings updated"));
    app.press("id:reload-valid").unwrap();
    app.wait_for("text:Keybindings updated").unwrap();
    assert!(
        app.screen()
            .shows("Keybindings configuration reloaded successfully.")
    );
    app.press("id:reload-valid").unwrap();
    app.press("id:reload-invalid").unwrap();
    app.wait_for("text:Invalid keybindings configuration")
        .unwrap();
    assert_eq!(
        app.screen()
            .texts()
            .into_iter()
            .filter(|text| *text == "Keybindings updated")
            .count(),
        1,
    );
    assert!(app.screen().shows("Expected a keybinding array"));
    assert!(
        app.screen()
            .matches("role:button[Open keybindings.json]")
            .unwrap()
    );
    app.press("role:button[Open keybindings.json]").unwrap();
    app.wait_for("text:Unable to open keybindings file")
        .unwrap();
    assert!(app.screen().shows("Editor command not found: code"));
    app.press_key("f9").unwrap();
    app.wait_for("text:Editor request checked").unwrap();
}

#[test]
fn the_keybindings_file_button_requires_scope_and_available_editors() {
    let mut ui_sets = crate::registries();
    let mut fixtures = Registry::new();
    fixtures.register::<ReadOnlyKeybindingNoticeProbe>();
    fixtures.register::<NoEditorKeybindingNoticeProbe>();
    ui_sets.push(fixtures);
    for (reason, root) in [
        ("read-only", Root::of::<ReadOnlyKeybindingNoticeProbe>()),
        ("no editors", Root::of::<NoEditorKeybindingNoticeProbe>()),
    ] {
        let mut app = Headless::start(EngineConfig {
            ui_sets: ui_sets.clone(),
            ..EngineConfig::new(root)
        })
        .unwrap();
        app.wait_for("text:Config loaded").unwrap();
        app.press("id:reload-invalid").unwrap();
        app.wait_for("text:Invalid keybindings configuration")
            .unwrap();
        let action = "role:button[Open keybindings.json]";
        assert!(app.screen().matches(action).unwrap(), "{reason}");
        assert!(!app.screen().enabled(action).unwrap(), "{reason}");
    }
}
