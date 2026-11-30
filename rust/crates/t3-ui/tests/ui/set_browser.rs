//! Drives the Browser settings route against a fake, reconnectable environment.
use crate::support::DESKTOP;
use futures::{FutureExt, executor::block_on};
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
    testing::{CallKind, environment::FakeEnvironment},
    types::{EnvironmentId, ThreadId, ThreadKey},
};
use t3_contracts::settings::ClientSettingsSchema;
use t3_ui::{
    runtime::{Rt, host::Choice, services::links::link_opener},
    screens::{
        panel::PanelHost,
        settings::shell,
        thread::markdown::{base::chat_markdown, links::MarkdownLinkContext},
    },
    state::nav::{Navigator, Route, SettingsPage},
    theme,
};

const REPORT: &str = "preview.reportProfiles";
const DISCOVERY: &str = "subscribeDiscoveredLocalServers";
const PROFILE: &str = "role:combobox[Default browser profile]";
const SEARCH: &str = "role:combobox[Search engine]";
const LINK_TARGET: &str = "role:combobox[Open links in]";
const OPEN: &str = "preview.open";
const LINK_URL: &str = "https://example.test/";

#[derive(Clone, Copy, PartialEq, Eq)]
enum BrowserHost {
    Ready,
    Empty,
    DiscoveryFailed,
    Unavailable,
    Unsupported,
    Restricted,
    Disconnected,
}

impl BrowserHost {
    const ALL: [Self; 7] = [
        Self::Ready,
        Self::Empty,
        Self::DiscoveryFailed,
        Self::Unavailable,
        Self::Unsupported,
        Self::Restricted,
        Self::Disconnected,
    ];
}

#[derive(Clone, PartialEq, Props)]
struct FixtureProps {
    host: usize,
    hold_save: bool,
}

fn settings_key() -> StorageKey {
    StorageKey::new("client-settings", None, "t3code:client-settings:v1")
}

#[component]
fn BrowserFixture(props: FixtureProps) -> impl IntoElement {
    theme::install(&theme::ThemeChoice::default());
    provide_context(Navigator::new(Route::Settings(SettingsPage::Browser)));
    let owner = Owner::current();
    let spawn_task: Spawner = Rc::new(move |future| {
        owner.run(|| {
            spawn(future);
        })
    });
    let host = BrowserHost::ALL[props.host];
    let environment = EnvironmentId("browser-host".into());
    let server = FakeEnvironment::new(&environment.0, spawn_task.clone());
    let scopes: &[&str] = if host == BrowserHost::Restricted {
        &["orchestration:read"]
    } else {
        &["orchestration:read", "preview:operate"]
    };
    server.set_permissions(scopes);
    if host != BrowserHost::Unsupported {
        server.edit_config(|config| {
            config["environment"]["capabilities"]["serverBrowser"] =
                json!(host != BrowserHost::Unavailable);
        });
    }
    let rows = if host == BrowserHost::Ready {
        json!([{"host":"localhost","port":5173,"url":"http://localhost:5173",
            "processName":null,"pid":null,"terminal":null}])
    } else {
        json!([])
    };
    if host != BrowserHost::DiscoveryFailed {
        server.register(DISCOVERY, CallKind::Stream);
        server.stream_snapshot(
            DISCOVERY,
            vec![json!({"servers":rows,"scannedAt":"2026-11-30T00:00:00Z"})],
        );
        server.stream_snapshot(
            DISCOVERY,
            vec![json!({"servers":[],"scannedAt":"2026-11-30T00:00:01Z"})],
        );
    }
    server.register(REPORT, CallKind::Unary);
    server.register(OPEN, CallKind::Unary);
    server.reply(OPEN, Ok(json!({
        "threadId":"thread", "tabId":"settings-tab",
        "navStatus":{"_tag":"Success","url":LINK_URL,"title":"Fixture page"},
        "canGoBack":false,"canGoForward":false,"runtime":"server","updatedAt":"2026-11-30T00:00:00Z"
    })));
    let held = if props.hold_save {
        Some(server.defer_reply(REPORT))
    } else {
        server.reply(REPORT, Ok(json!(null)));
        None
    };
    let platform = server.platform();
    let settings: ClientSettingsSchema = serde_json::from_value(json!({
        "browserProfiles": [
            {"id":"work","name":"Work profile","kind":"persistent"},
            {"id":"work","name":"Duplicate profile","kind":"persistent"},
            {"id":"incognito","name":"Other incognito","kind":"incognito"}
        ],
        "browserDefaultAppearance":"dark"
    }))
    .expect("fixture settings");
    let key = settings_key();
    let record = Record::new(&key.namespace, None, &key.record, 1, settings);
    block_on(platform.write(
        StorageArea::Ordinary,
        vec![StorageWrite {
            key,
            value: Some(serde_json::to_vec(&record).expect("encode settings")),
        }],
    ))
    .expect("seed settings");

    let store = ClientStore::default();
    let client = ClientRuntime::new(
        platform.clone(),
        store.clone(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        spawn_task.clone(),
    );
    if host != BrowserHost::Disconnected {
        let pairing = client.pair(server.pairing());
        spawn_task(
            async move {
                pairing.await.expect("pair browser environment");
            }
            .boxed_local(),
        );
    }

    let inspection = signal(String::new());
    let inspect_client = client.clone();
    let inspect_server = server.clone();
    let thread = ThreadKey {
        environment: environment.clone(),
        thread: ThreadId("thread".into()),
    };
    let preview = client.browser_preview(thread.clone());
    let panel = PanelHost::new(Default::default(), |_| {});
    let tab = panel.panel(thread.clone());
    provide_context(panel);
    provide_context(link_opener(&client));
    provide_context(MarkdownLinkContext {
        thread: Some(thread),
        ..Default::default()
    });
    let show_chat = signal(false);
    on_key("ctrl+shift+b", move |_| show_chat.set(true));
    on_key("ctrl+shift+i", move |_| {
        let platform = platform.clone();
        let reports = inspect_server.calls(REPORT);
        let opened = inspect_server.calls(OPEN);
        let address = preview.address("rust browser");
        let client = inspect_client.clone();
        spawn(async move {
            let raw = platform
                .get(StorageArea::Ordinary, settings_key())
                .await
                .expect("read settings")
                .expect("saved record");
            let record: serde_json::Value = serde_json::from_slice(&raw).expect("decode settings");
            let settings = &record["payload"];
            assert_eq!(settings["browserDefaultAppearance"], "dark");
            client
                .composer_preferences()
                .load()
                .await
                .expect("reload preferences");
            inspection.set(format!(
                "Saved profile {} · search {} · reports {} · address {}",
                settings["browserDefaultProfileId"]
                    .as_str()
                    .expect("profile id"),
                settings["browserSearchEngine"]
                    .as_str()
                    .expect("search engine"),
                reports.len(),
                address.unwrap_or_default()
            ));
            if settings["browserLinkTarget"] == "app" {
                assert_eq!(opened.len(), 1);
                assert_eq!(opened[0]["url"], LINK_URL);
                assert_eq!(opened[0]["runtime"], "server");
                inspection.set("Saved T3 Code for web links".into());
            }
            if reports.len() == 1 {
                assert_eq!(reports[0]["defaultProfileId"], "work");
            }
        });
    });
    let reconnect_client = client.clone();
    let reconnected = signal(false);
    on_key("ctrl+shift+r", move |_| {
        let _hold_reply = &held;
        assert_eq!(server.calls(REPORT).len(), 1, "save reached the old socket");
        let reconnect = reconnect_client.reconnect(&environment);
        spawn(async move {
            reconnect.await.expect("reconnect browser environment");
            reconnected.set(true);
        });
    });
    provide_context(Rt::new(store, Rc::new(client.clone()), Choice::Client));
    view()
        .flex_1()
        .child(text(move || inspection.get()))
        .child(text(move || {
            if reconnected.get() {
                "Browser environment reconnected"
            } else {
                ""
            }
        }))
        .child(dynamic(move || {
            if show_chat.get() {
                untracked(|| {
                    view()
                        .child(chat_markdown(
                            || format!("[Example link]({LINK_URL})"),
                            || false,
                        ))
                        .child(text(move || {
                            if tab.get().active().is_some() {
                                "Thread browser opened"
                            } else {
                                ""
                            }
                        }))
                        .into_element()
                })
            } else {
                untracked(|| shell::screen_for(SettingsPage::Browser, &client))
            }
        }))
}

fn start(host: BrowserHost, hold_save: bool) -> Headless {
    Headless::start(EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        ..EngineConfig::new(Root::new::<BrowserFixture>(move || FixtureProps {
            host: host as usize,
            hold_save,
        }))
    })
    .expect("headless Browser settings")
}

fn choose(app: &mut Headless, field: &str, option: &str) {
    app.press(field).expect("open browser picker");
    let option = format!("role:option[{option}]");
    app.wait_for(&option).expect("show browser choice");
    app.press(&option).expect("choose browser option");
}

#[test]
fn browser_selection_opens_chat_links_in_the_chosen_browser() {
    let mut app = start(BrowserHost::Ready, false);
    app.wait_for("Server browser available")
        .expect("browser capability");
    choose(&mut app, LINK_TARGET, "T3 Code");
    app.wait_for("text:T3 Code").expect("browser selection");
    app.press_key("ctrl+shift+b").expect("show thread content");
    app.press("role:link[Example link]")
        .expect("open a real chat link");
    app.wait_for("Thread browser opened")
        .expect("link opened a preview tab");
    app.press_key("ctrl+shift+i")
        .expect("read stored browser choice and RPC");
    app.wait_for("Saved T3 Code for web links")
        .expect("the browser choice persisted");
}

#[test]
fn search_engine_selection_updates_preview_address_resolution() {
    let mut app = start(BrowserHost::Ready, false);
    app.wait_for("Server browser available")
        .expect("browser capability");
    choose(&mut app, SEARCH, "Google");
    app.press_key("ctrl+shift+i")
        .expect("read saved preference");
    app.wait_for("Saved profile default · search google · reports 0 · address https://www.google.com/search?q=rust%20browser")
        .expect("preview uses the chosen search engine");
}

#[test]
fn default_profile_selection_reports_and_persists() {
    let mut app = start(BrowserHost::Ready, false);
    app.wait_for("Server browser available")
        .expect("browser capability");
    app.press(PROFILE).expect("open profile picker");
    app.wait_for("role:option[Work profile]")
        .expect("saved user profile");
    assert!(!app.screen().shows("Duplicate profile"));
    assert!(!app.screen().shows("Other incognito"));
    app.press("role:option[Work profile]")
        .expect("choose profile");
    app.wait_for("text:Work profile").expect("chosen profile");
    app.press_key("ctrl+shift+i")
        .expect("reload from device storage");
    app.wait_for("Saved profile work · search duckduckgo · reports 1 · address https://duckduckgo.com/?q=rust%20browser")
        .expect("profile persisted and reported exactly once");
}

#[test]
fn status_follows_the_sessions_capability_and_discovery_stream() {
    for (host, compatibility, discovery) in [
        (
            BrowserHost::Ready,
            "Server browser available",
            "1 local server discovered",
        ),
        (
            BrowserHost::Empty,
            "Server browser available",
            "No local servers discovered",
        ),
        (
            BrowserHost::DiscoveryFailed,
            "Server browser available",
            "Local server discovery unavailable",
        ),
        (
            BrowserHost::Unavailable,
            "Browser unavailable",
            "No local servers discovered",
        ),
        (
            BrowserHost::Unsupported,
            "This environment does not advertise a server browser.",
            "Local server discovery unavailable",
        ),
        (
            BrowserHost::Restricted,
            "This connection does not allow browser previews.",
            "Local server discovery unavailable",
        ),
        (
            BrowserHost::Disconnected,
            "Connect to an environment to check browser support.",
            "Local server discovery unavailable",
        ),
    ] {
        let mut app = start(host, false);
        app.wait_for(compatibility)
            .expect("session browser compatibility");
        app.wait_for(discovery).expect("live discovery status");
        if !matches!(
            host,
            BrowserHost::Ready | BrowserHost::Empty | BrowserHost::DiscoveryFailed
        ) {
            assert_eq!(app.screen().enabled(PROFILE), Ok(false));
        }
    }
}

#[test]
fn reconnect_during_profile_save_keeps_the_saved_selection() {
    let mut app = start(BrowserHost::Ready, true);
    app.wait_for("1 local server discovered")
        .expect("old discovery stream");
    choose(&mut app, PROFILE, "Work profile");
    app.wait_for("Saving browser settings…")
        .expect("waiting for old socket");
    app.press_key("ctrl+shift+r")
        .expect("reconnect during save");
    app.wait_for("Browser environment reconnected")
        .expect("new socket");
    app.wait_for("Connection or selection changed. Review and try again.")
        .expect("stale save notice");
    app.wait_for("No local servers discovered")
        .expect("new discovery stream");
    assert!(!app.screen().shows("1 local server discovered"));
    app.press_key("ctrl+shift+i").expect("read saved state");
    app.wait_for("Saved profile default · search duckduckgo · reports 1 · address https://duckduckgo.com/?q=rust%20browser")
        .expect("interrupted selection was neither persisted nor replayed");
}
