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
const CLEAR: &str = "preview.clearProfile";
const LINK_URL: &str = "https://example.test/";
const CHAT_LINK: &str = "role:link[Example link]";
const CUSTOM_URL: &str = "https://old.example/?q=%s";
const EDITED_URL: &str = "https://new.example/?q=%s";
const UNKNOWN: &str = "Connection lost. The change may not have applied.";

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Scenario {
    #[default]
    Default,
    AppLink,
    RejectedOpen,
    HeldOpen,
    CustomSearch,
    HeldRemoval,
    AgentAccess,
    HeldHydration,
    FullProfiles,
}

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
    hold_report: bool,
    scenario: usize,
}

fn settings_key() -> StorageKey {
    StorageKey::new("client-settings", None, "t3code:client-settings:v1")
}

#[component]
fn BrowserFixture(props: FixtureProps) -> impl IntoElement {
    theme::install(&theme::ThemeChoice::default());
    let nav = Navigator::new(Route::Settings(SettingsPage::Browser));
    provide_context(nav);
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
    server.register(CLEAR, CallKind::Unary);
    let scenario = [
        Scenario::Default,
        Scenario::AppLink,
        Scenario::RejectedOpen,
        Scenario::HeldOpen,
        Scenario::CustomSearch,
        Scenario::HeldRemoval,
        Scenario::AgentAccess,
        Scenario::HeldHydration,
        Scenario::FullProfiles,
    ][props.scenario];
    if scenario == Scenario::AgentAccess {
        server.set_permissions(&["orchestration:read", "preview:operate", "settings:write"]);
        server.register("server.updateSettings", CallKind::Unary);
        let mut response = serde_json::Value::Null;
        server.edit_config(|config| {
            config["settings"]["enableAgentBrowserAccess"] = json!(true);
            response = config["settings"].clone();
            response["enableAgentBrowserAccess"] = json!(false);
        });
        server.reply("server.updateSettings", Ok(response));
    }
    if scenario == Scenario::HeldRemoval {
        let reply = stored(Some(server.defer_reply(CLEAR)));
        on_key("f10", move |_| {
            reply
                .replace(None)
                .expect("held profile clear")
                .send(Err(json!({
                    "_tag":"EnvironmentAuthorizationError",
                    "requiredScope":"preview:operate",
                    "message":"fixture rejection"
                })))
                .expect("reject profile clear");
        });
    }
    server.reply(CLEAR, Ok(json!(null)));
    server.reply(CLEAR, Ok(json!(null)));
    let held_open = (scenario == Scenario::HeldOpen).then(|| server.defer_reply(OPEN));
    if scenario == Scenario::RejectedOpen {
        server.reply(
            OPEN,
            Err(json!({
                "_tag":"PreviewInvalidUrlError", "rawUrl":LINK_URL, "detail":"fixture rejection"
            })),
        );
    }
    server.reply(OPEN, Ok(json!({
        "threadId":"thread", "tabId":"settings-tab",
        "navStatus":{"_tag":"Success","url":LINK_URL,"title":"Fixture page"},
        "canGoBack":false,"canGoForward":false,"runtime":"server","updatedAt":"2026-11-30T00:00:00Z"
    })));
    server.reply(REPORT, Ok(json!(null)));
    let held = if props.hold_report {
        Some(server.defer_reply(REPORT))
    } else {
        server.reply(REPORT, Ok(json!(null)));
        None
    };
    let platform = server.platform();
    let mut settings: ClientSettingsSchema = serde_json::from_value(json!({
        "browserProfiles": [
            {"id":"work","name":"Work profile","kind":"persistent"},
            {"id":"work","name":"Duplicate profile","kind":"persistent"},
            {"id":"incognito","name":"Other incognito","kind":"incognito"}
        ],
        "browserDefaultAppearance":"dark"
    }))
    .expect("fixture settings");
    match scenario {
        Scenario::Default
        | Scenario::HeldRemoval
        | Scenario::AgentAccess
        | Scenario::HeldHydration => {}
        Scenario::FullProfiles => {
            use t3_contracts::browser_profile::{
                BROWSER_PROFILE_MAX_COUNT, BrowserProfile, BrowserProfileKind,
            };
            for index in settings.browser_profiles.len()..BROWSER_PROFILE_MAX_COUNT {
                settings.browser_profiles.push(BrowserProfile {
                    id: format!("profile-{index}"),
                    name: format!("Profile {index}"),
                    kind: BrowserProfileKind::Persistent,
                });
            }
        }
        Scenario::CustomSearch => {
            settings.browser_search_engine = t3_contracts::settings::BrowserSearchEngine::Custom;
            settings.browser_custom_search_url = CUSTOM_URL.into();
        }
        Scenario::AppLink | Scenario::RejectedOpen | Scenario::HeldOpen => {
            settings.browser_link_target = t3_contracts::settings::BrowserLinkTarget::App;
        }
    }
    let key = settings_key();
    let record = Record::new(&key.namespace, None, &key.record, 1, settings);
    let encoded = serde_json::to_vec(&record).expect("encode settings");
    block_on(platform.write(
        StorageArea::Ordinary,
        vec![StorageWrite {
            key: key.clone(),
            value: Some(encoded.clone()),
        }],
    ))
    .expect("seed settings");

    let held_storage = stored(
        (scenario == Scenario::HeldHydration).then(|| (server.defer_read(key), Some(encoded))),
    );
    {
        let platform = platform.clone();
        let server = server.clone();
        on_key("f6", move |_| {
            if let Some((release, bytes)) = held_storage.replace(None) {
                release.send(bytes).expect("release settings read");
            } else {
                let platform = platform.clone();
                let server = server.clone();
                spawn(async move {
                    let bytes = platform
                        .get(StorageArea::Ordinary, settings_key())
                        .await
                        .expect("snapshot settings before holding read");
                    held_storage.replace(Some((server.defer_read(settings_key()), bytes)));
                });
            }
        });
    }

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
    {
        let prefs = client.composer_preferences();
        on_key("f4", move |_| {
            let prefs = prefs.clone();
            spawn(async move {
                prefs
                    .update(|settings| settings.browser_profiles[0].name = "Research".into())
                    .await
                    .expect("rename from another view");
            });
        });
    }
    {
        let server = server.clone();
        let offline = server.clone();
        on_key("f3", move |_| offline.disconnect_sockets());
        on_key("f7", move |_| {
            let writes = server.calls("server.updateSettings");
            let values = writes
                .iter()
                .map(|call| &call["patch"]["enableAgentBrowserAccess"])
                .collect::<Vec<_>>();
            inspection.set(format!(
                "Profile clear calls {}. Agent access patches {values:?}",
                server.calls(CLEAR).len()
            ));
        });
    }
    {
        let store = store.clone();
        let environment = environment.clone();
        on_key("f5", move |_| {
            let snapshot = store.snapshot();
            let state = &snapshot.environments[&environment];
            let mut config = state.config.as_deref().expect("connected config").clone();
            config.environment.capabilities.server_browser = Some(false);
            assert!(store.set_config(&environment, state.session, config));
        });
    }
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
    {
        let server = server.clone();
        on_key("ctrl+shift+d", move |_| {
            let _hold = &held_open;
            server.disconnect_sockets();
        });
    }
    {
        let platform = platform.clone();
        let server = server.clone();
        on_key("ctrl+shift+p", move |_| {
            inspection.set(format!(
                "External opens {} · preview opens {}",
                platform.fake.opened_urls().len(),
                server.calls(OPEN).len(),
            ));
        });
    }
    {
        let preview = preview.clone();
        on_key("f8", move |_| {
            inspection.set(preview.address("rust browser").unwrap_or_default());
        });
    }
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
                "Saved profile {} · search {} · reports {} · address {} · custom URL \u{201c}{}\u{201d}",
                settings["browserDefaultProfileId"]
                    .as_str()
                    .expect("profile id"),
                settings["browserSearchEngine"]
                    .as_str()
                    .expect("search engine"),
                reports.len(),
                address.unwrap_or_default(),
                settings["browserCustomSearchUrl"].as_str().expect("custom URL"),
            ));
            if settings["browserLinkTarget"] == "app" && opened.len() == 1 {
                assert_eq!(opened.len(), 1);
                assert_eq!(opened[0]["url"], LINK_URL);
                assert_eq!(opened[0]["runtime"], "server");
                inspection.set("Saved T3 Code for web links".into());
            }
        });
    });
    {
        let server = server.clone();
        let platform = server.platform();
        on_key("f9", move |_| {
            let calls = server.calls(CLEAR);
            let platform = platform.clone();
            spawn(async move {
                let raw = platform
                    .get(StorageArea::Ordinary, settings_key())
                    .await
                    .expect("read settings")
                    .expect("stored settings");
                let record: Record<ClientSettingsSchema> =
                    serde_json::from_slice(&raw).expect("settings");
                let settings = record.payload;
                let names = settings
                    .browser_profiles
                    .iter()
                    .map(|profile| profile.name.as_str())
                    .collect::<Vec<_>>();
                let cleared = calls
                    .iter()
                    .map(|call| call["profileId"].as_str().expect("profile id"))
                    .collect::<Vec<_>>();
                let viewport = serde_json::to_string(&settings.browser_default_viewport)
                    .expect("viewport JSON");
                let appearance = serde_json::to_string(&settings.browser_default_appearance)
                    .expect("appearance JSON");
                inspection.set(format!(
                    "Profiles {names:?}; selected {}; cleared {cleared:?}; viewport {viewport}; zoom {}; appearance {appearance}; float {}",
                    settings.browser_default_profile_id, settings.browser_default_zoom_factor,
                    settings.browser_auto_show_floating_preview,
                ));
            });
        });
    }
    let reconnect_client = client.clone();
    let reconnected = signal(false);
    on_key("ctrl+shift+r", move |_| {
        let _hold_reply = &held;
        assert_eq!(
            server.calls(REPORT).last().expect("profile report")["defaultProfileId"],
            "work",
            "profile report reached the old socket",
        );
        server.reply(REPORT, Ok(json!(null)));
        let reconnect = reconnect_client.reconnect(&environment);
        spawn(async move {
            reconnect.await.expect("reconnect browser environment");
            reconnected.set(true);
        });
    });
    provide_context(Rt::new(store, Rc::new(client.clone()), Choice::Client));
    let page = view()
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
                        .child(t3_ui::ui::input::text_field(
                            signal(String::new()),
                            "Message".into(),
                            "Message".into(),
                            t3_ui::ui::input::InputSize::Default,
                            || {},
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
            } else if let Route::Settings(page) = nav.top() {
                untracked(|| shell::screen_for(page, &client))
            } else {
                text("Settings closed").into_element()
            }
        }));
    t3_ui::ui::toast::toast_provider(page, t3_ui::ui::toast::Position::TopRight)
}

fn start(host: BrowserHost, hold_report: bool) -> Headless {
    start_scenario(host, hold_report, Scenario::Default)
}

fn start_scenario(host: BrowserHost, hold_report: bool, scenario: Scenario) -> Headless {
    start_scenario_at(host, hold_report, scenario, DESKTOP)
}

fn start_scenario_at(
    host: BrowserHost,
    hold_report: bool,
    scenario: Scenario,
    viewport: (f32, f32),
) -> Headless {
    Headless::start(EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(viewport.0), px(viewport.1)),
        environment: nsh_core::platform::Environment {
            os: nsh_core::platform::Os::Linux,
            idiom: nsh_core::platform::Idiom::Desktop,
            ..Default::default()
        },
        ..EngineConfig::new(Root::new::<BrowserFixture>(move || FixtureProps {
            host: host as usize,
            hold_report,
            scenario: scenario as usize,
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
    app.wait_for("Saved profile default · search google · reports 1 · address https://www.google.com/search?q=rust%20browser · custom URL “”")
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
    app.wait_for("Saved profile work · search duckduckgo · reports 2 · address https://duckduckgo.com/?q=rust%20browser · custom URL “”")
        .expect("profile persisted and reached the server");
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
    }
}

#[test]
fn reconnect_during_profile_report_keeps_the_device_selection() {
    let mut app = start(BrowserHost::Ready, true);
    app.wait_for("1 local server discovered")
        .expect("old discovery stream");
    choose(&mut app, PROFILE, "Work profile");
    app.wait_for("text:Work profile").expect("saved profile");
    app.settle();
    app.press_key("ctrl+shift+r")
        .expect("reconnect during the report");
    app.wait_for("Browser environment reconnected")
        .expect("new socket");
    app.wait_for("No local servers discovered")
        .expect("new discovery stream");
    assert!(!app.screen().shows("1 local server discovered"));
    assert!(!app.screen().shows(UNKNOWN));
    app.press_key("ctrl+shift+i").expect("read saved state");
    app.wait_for("Saved profile work · search duckduckgo · reports 3 · address https://duckduckgo.com/?q=rust%20browser · custom URL “”")
        .expect("device selection persisted and the reporter sent it again on reconnect");
}

fn show_chat(app: &mut Headless) {
    app.press_key("ctrl+shift+b").expect("show thread content");
    app.wait_for(CHAT_LINK).expect("show thread link");
}

fn assert_opens(app: &mut Headless, external: usize, preview: usize) {
    app.press_key("ctrl+shift+p").expect("inspect link opens");
    app.wait_for(&format!(
        "External opens {external} · preview opens {preview}"
    ))
    .expect("route chat link");
}

#[test]
fn modified_click_uses_the_default_browser_with_or_without_editable_focus() {
    for focus in [None, Some("label:Message")] {
        for modifier in ["ctrl", "cmd"] {
            let mut app = start_scenario(BrowserHost::Ready, false, Scenario::AppLink);
            app.wait_for("Server browser available").expect("connect");
            show_chat(&mut app);
            if let Some(focus) = focus {
                app.type_text(focus, "draft").expect("focus the input");
            }
            app.hold_keys(modifier, true).expect("hold modifier");
            app.press(CHAT_LINK).expect("modified click");
            app.hold_keys(modifier, false).expect("release modifier");
            assert_opens(&mut app, 1, 0);
        }
    }
}

#[test]
fn unsupported_browser_falls_back_without_sending_preview_open() {
    let mut app = start_scenario(BrowserHost::Unsupported, false, Scenario::AppLink);
    app.wait_for("This environment does not advertise a server browser.")
        .expect("connected to an older host");
    show_chat(&mut app);
    app.press(CHAT_LINK).expect("click link");
    assert_opens(&mut app, 1, 0);
}

#[test]
fn failed_preview_open_falls_back_to_the_default_browser() {
    let mut app = start_scenario(BrowserHost::Ready, false, Scenario::RejectedOpen);
    app.wait_for("Server browser available").expect("connect");
    show_chat(&mut app);
    app.press(CHAT_LINK).expect("click link");
    assert_opens(&mut app, 1, 1);
}

#[test]
fn lost_preview_open_reply_warns_and_falls_back() {
    let mut app = start_scenario(BrowserHost::Ready, false, Scenario::HeldOpen);
    app.wait_for("Server browser available").expect("connect");
    show_chat(&mut app);
    app.press(CHAT_LINK).expect("click link");
    assert_opens(&mut app, 0, 1);
    app.press_key("ctrl+shift+d").expect("drop the open reply");
    app.wait_for(UNKNOWN).expect("unknown delivery toast");
    assert_opens(&mut app, 1, 1);
}

#[test]
fn device_browser_preferences_save_without_a_server_browser() {
    for (host, status) in [
        (BrowserHost::Unavailable, "Browser unavailable"),
        (
            BrowserHost::Unsupported,
            "This environment does not advertise a server browser.",
        ),
        (
            BrowserHost::Restricted,
            "This connection does not allow browser previews.",
        ),
        (
            BrowserHost::Disconnected,
            "Connect to an environment to check browser support.",
        ),
    ] {
        let mut app = start(host, false);
        app.wait_for(status).expect("browser capability");
        choose(&mut app, LINK_TARGET, "T3 Code");
        app.wait_for("text:T3 Code").expect("saved link target");
        choose(&mut app, SEARCH, "Google");
        app.wait_for("text:Google").expect("saved search engine");
        choose(&mut app, PROFILE, "Work profile");
        app.wait_for("text:Work profile").expect("saved profile");
        app.press_key("ctrl+shift+i")
            .expect("read stored preferences");
        app.wait_for("Saved profile work · search google · reports 0 · address https://www.google.com/search?q=rust%20browser · custom URL “”")
            .expect("device preferences persisted without any server report");
    }
}

fn edit_custom_search(app: &mut Headless, draft: &str) {
    app.wait_for(&format!("text:{CUSTOM_URL}"))
        .expect("stored custom URL");
    app.clear(&format!("text:{CUSTOM_URL}"))
        .expect("clear field");
    app.type_text("text:https://example.com/search?q=%s", draft)
        .expect("edit custom URL");
}

#[test]
fn invalid_custom_search_saves_and_falls_back_with_an_explanation() {
    let mut app = start_scenario(BrowserHost::Ready, false, Scenario::CustomSearch);
    edit_custom_search(&mut app, "ftp://new.example/%s\n");
    app.wait_for("Enter an http or https URL containing %s. Searches use DuckDuckGo until then.")
        .expect("invalid template feedback");
    app.press_key("ctrl+shift+i")
        .expect("read stored custom URL");
    app.wait_for(
        "Saved profile default · search custom · reports 1 · address https://duckduckgo.com/?q=rust%20browser · custom URL “ftp://new.example/%s”",
    )
    .expect("invalid preference persisted and resolves to DuckDuckGo");
}

#[test]
fn valid_custom_search_saves_on_blur() {
    let mut app = start_scenario(BrowserHost::Ready, false, Scenario::CustomSearch);
    edit_custom_search(&mut app, "https://new.example/?q=%s");
    app.press_key("tab").expect("move focus out of the field");
    app.press_key("f8").expect("resolve an address-bar search");
    app.wait_for("text:https://new.example/?q=rust%20browser")
        .expect("new search template applied on blur");
}

fn assert_saved_custom_url(app: &mut Headless) {
    assert_persisted_custom_url(app, EDITED_URL);
}

fn assert_persisted_custom_url(app: &mut Headless, value: &str) {
    app.press_key("ctrl+shift+i").expect("read device settings");
    app.settle();
    let screen = app.screen();
    let saved = screen
        .texts()
        .into_iter()
        .find(|text| text.starts_with("Saved profile "))
        .expect("device settings inspection");
    assert!(
        saved.ends_with(&format!("custom URL “{value}”")),
        "custom URL edit should persist without Enter or Tab: {saved}"
    );
}

#[test]
fn custom_search_saves_when_clicking_another_settings_section() {
    let mut app = start_scenario(BrowserHost::Ready, false, Scenario::CustomSearch);
    edit_custom_search(&mut app, EDITED_URL);
    app.press("role:button[General]").expect("click General");
    app.wait_for("Notifications")
        .expect("General settings opened");
    assert_saved_custom_url(&mut app);
}

#[test]
fn custom_search_saves_when_clicking_close() {
    let mut app = start_scenario(BrowserHost::Ready, false, Scenario::CustomSearch);
    edit_custom_search(&mut app, EDITED_URL);
    app.press("role:button[Close]").expect("click Close");
    app.wait_for("Settings closed").expect("settings closed");
    assert_saved_custom_url(&mut app);
}

#[test]
fn custom_search_saves_when_choosing_another_engine() {
    let mut app = start_scenario(BrowserHost::Ready, false, Scenario::CustomSearch);
    edit_custom_search(&mut app, EDITED_URL);
    choose(&mut app, SEARCH, "Google");
    app.wait_for("text:Google").expect("Google selected");
    assert_saved_custom_url(&mut app);
    choose(&mut app, SEARCH, "Custom");
    app.wait_for(&format!("text:{EDITED_URL}"))
        .expect("custom URL restored");
}

#[test]
fn reset_actions_restore_device_defaults_and_clear_custom_search() {
    let mut app = start_scenario(BrowserHost::Ready, false, Scenario::CustomSearch);
    app.wait_for("Server browser available").expect("connect");
    choose(&mut app, LINK_TARGET, "T3 Code");
    app.press("role:button[Reset link target to default]")
        .expect("reset links");
    app.wait_for("text:Your default browser")
        .expect("default browser");
    edit_custom_search(&mut app, EDITED_URL);
    app.press("role:button[Reset search engine to default]")
        .expect("reset search");
    app.wait_for("text:DuckDuckGo")
        .expect("default search engine");
    app.press_key("ctrl+shift+i")
        .expect("read persisted settings");
    app.wait_for("Saved profile default · search duckduckgo · reports 1 · address https://duckduckgo.com/?q=rust%20browser · custom URL “”")
        .expect("search reset cleared the custom URL");
    show_chat(&mut app);
    app.press(CHAT_LINK).expect("click link");
    assert_opens(&mut app, 1, 0);
}

#[test]
fn invalid_or_empty_search_drafts_save_on_leave_and_fall_back() {
    for draft in ["invalid search", ""] {
        let mut app = start_scenario(BrowserHost::Ready, false, Scenario::CustomSearch);
        if draft.is_empty() {
            app.wait_for(&format!("text:{CUSTOM_URL}"))
                .expect("existing search URL");
            app.clear(&format!("text:{CUSTOM_URL}"))
                .expect("clear the search field");
        } else {
            edit_custom_search(&mut app, draft);
        }
        app.press("role:button[General]")
            .expect("leave Browser settings");
        app.wait_for("Notifications").expect("General settings");
        assert_persisted_custom_url(&mut app, draft);
        app.press("role:button[Browser]")
            .expect("return to Browser");
        app.wait_for(
            "Enter an http or https URL containing %s. Searches use DuckDuckGo until then.",
        )
        .expect("explain the fallback for the saved draft");
        app.press_key("f8")
            .expect("resolve a search using the saved template");
        app.wait_for("text:https://duckduckgo.com/?q=rust%20browser")
            .expect("use fallback search");
    }
}

#[test]
fn invalid_search_draft_survives_changing_the_search_engine() {
    let mut app = start_scenario(BrowserHost::Ready, false, Scenario::CustomSearch);
    edit_custom_search(&mut app, "invalid search");
    choose(&mut app, SEARCH, "Google");
    app.wait_for("text:Google").expect("select Google");
    assert_persisted_custom_url(&mut app, "invalid search");
    choose(&mut app, SEARCH, "Custom");
    app.wait_for("Enter an http or https URL containing %s. Searches use DuckDuckGo until then.")
        .expect("show the fallback message on returning to Custom");
}

#[test]
fn blank_profile_can_be_created_renamed_on_leave_and_removed_with_confirmation() {
    let mut app = start(BrowserHost::Ready, false);
    app.wait_for("Server browser available").expect("connect");
    app.press("role:button[Add profile]")
        .expect("open profile menu");
    app.press("role:menuitem[Blank profile]")
        .expect("create blank profile");
    let rename = "label:Rename New profile";
    app.wait_for(rename).expect("blank profile exists");
    app.clear(rename).expect("clear profile name");
    app.type_text(rename, "Research")
        .expect("edit profile name");
    app.press("role:button[General]")
        .expect("leave after editing");
    app.wait_for("Notifications").expect("General settings");
    app.press("role:button[Browser]")
        .expect("return to profiles");
    app.wait_for("label:Rename Research")
        .expect("rename persisted");
    app.press("role:button[Research options]")
        .expect("open profile options");
    app.press("role:menuitem[Remove profile and data]")
        .expect("request removal");
    app.wait_for("Remove “Research”?").expect("confirmation");
    assert_inspection(&mut app, "cleared []");
    app.press("role:button[Cancel]").expect("cancel removal");
    assert!(
        app.screen()
            .matches("label:Rename Research")
            .expect("profile selector")
    );
    app.press("role:button[Research options]")
        .expect("open profile options again");
    app.press("role:menuitem[Remove profile and data]")
        .expect("request removal again");
    app.press("role:button[Remove profile]")
        .expect("confirm removal");
    app.settle();
    assert!(
        !app.screen()
            .matches("label:Rename Research")
            .expect("profile selector")
    );
}

#[test]
fn confirming_clear_on_default_keeps_the_profile() {
    let mut app = start(BrowserHost::Ready, false);
    app.wait_for("Server browser available").expect("connect");
    app.press("role:button[Default options]")
        .expect("open default profile options");
    assert!(
        !app.screen()
            .matches("role:menuitem[Remove profile and data]")
            .expect("remove item selector")
    );
    app.press("role:menuitem[Clear cookies and cache]")
        .expect("request clear");
    app.wait_for("Clear “Default”’s cookies and cache?")
        .expect("confirmation");
    app.press("role:button[Clear data]").expect("confirm clear");
    app.wait_for("Cleared Default’s cookies and cache")
        .expect("clear succeeded");
    assert_inspection(&mut app, "selected default; cleared [\"default\"]");
}

#[test]
fn advanced_controls_save_viewport_zoom_appearance_and_floating_defaults() {
    let mut app = start_scenario_at(
        BrowserHost::Ready,
        false,
        Scenario::Default,
        (1280.0, 2200.0),
    );
    app.wait_for("Server browser available").expect("connect");
    app.press("role:button[Advanced]")
        .expect("expand browser defaults");
    let viewport = "role:combobox[Default browser viewport]";
    choose(&mut app, viewport, "iPhone SE");
    app.press("role:button[Rotate to landscape]")
        .expect("rotate viewport");
    choose(&mut app, "role:combobox[Default browser zoom]", "125%");
    choose(
        &mut app,
        "role:combobox[Default browser appearance]",
        "Light",
    );
    app.press("role:switch[Auto-show floating preview]")
        .expect("turn off floating preview");
    assert_inspection(
        &mut app,
        "viewport {\"_tag\":\"preset\",\"width\":667,\"height\":375,\"presetId\":\"iphone-se\"}; zoom 1.25; appearance \"light\"; float false",
    );

    let width = "label:Default viewport width";
    app.clear(width).expect("select width");
    app.type_text(width, "900")
        .expect("edit the width without Enter");
    app.press("role:button[Advanced]")
        .expect("collapse viewport defaults");
    assert_inspection(
        &mut app,
        "viewport {\"_tag\":\"freeform\",\"width\":900,\"height\":375}",
    );

    app.press("role:button[Advanced]")
        .expect("open viewport defaults again");
    app.clear(width).expect("select width");
    app.type_text(width, "901")
        .expect("edit the width again without Enter");
    app.press("role:button[General]").expect("leave Settings");
    app.wait_for("Notifications").expect("General settings");
    assert_inspection(
        &mut app,
        "viewport {\"_tag\":\"freeform\",\"width\":901,\"height\":375}",
    );
}

fn assert_inspection(app: &mut Headless, expected: &str) {
    app.press_key("f9").expect("inspect persisted settings");
    app.settle();
    let texts = app.screen().texts();
    assert!(
        texts
            .iter()
            .any(|line| line.starts_with("Profiles ") && line.contains(expected)),
        "Expected {expected:?} in persisted settings. Got {texts:?}"
    );
}

#[test]
fn a_pending_removal_stays_open_and_explains_a_rejected_clear() {
    let mut app = start_scenario(BrowserHost::Ready, false, Scenario::HeldRemoval);
    app.wait_for("Server browser available").expect("connect");
    app.press("role:button[Work profile options]")
        .expect("open profile options");
    app.press("role:menuitem[Remove profile and data]")
        .expect("request removal");
    app.press("role:button[Remove profile]")
        .expect("confirm removal");
    app.wait_for("Removing…").expect("clear in flight");
    app.press_key("escape")
        .expect("attempt to dismiss while removing");
    assert!(app.screen().shows("Remove “Work profile”?"));
    app.press_key("f10").expect("reject profile clear");
    app.wait_for("Profile data could not be deleted. Try again.")
        .expect("explain refusal");
    app.press("role:button[Cancel]")
        .expect("leave the failed confirmation");
    assert!(
        app.screen()
            .matches("label:Rename Work profile")
            .expect("profile field")
    );
}

fn tall_browser(host: BrowserHost, scenario: Scenario) -> Headless {
    start_scenario_at(host, false, scenario, (1280.0, 2200.0))
}

#[test]
fn agent_access_switch_sends_the_requested_value() {
    let mut app = tall_browser(BrowserHost::Ready, Scenario::AgentAccess);
    app.wait_for("Server browser available").expect("connect");
    app.press("role:switch[Agent browser access]")
        .expect("turn agent access off");
    app.press_key("f7").expect("inspect RPC");
    app.wait_for("text:Profile clear calls 0. Agent access patches [Bool(false)]")
        .expect("the checked switch sends false");
}

#[test]
fn busy_confirmation_blocks_normal_press_and_a_delivered_second_press() {
    let mut app = tall_browser(BrowserHost::Ready, Scenario::HeldRemoval);
    app.wait_for("Server browser available").expect("connect");
    app.press("role:button[Work profile options]")
        .expect("open options");
    app.press("role:menuitem[Remove profile and data]")
        .expect("open removal");
    app.press("role:button[Remove profile]")
        .expect("send clear");
    app.wait_for("Removing…").expect("in flight");
    let screen = app.screen();
    assert!(
        screen
            .matches("role:button[Removing…]")
            .expect("confirm button")
    );
    assert_eq!(
        screen.press_target("role:button[Removing…]"),
        Ok(None),
        "confirm is disabled"
    );
    assert_eq!(
        screen.press_target("role:button[Add profile]"),
        Ok(None),
        "profile edits are disabled"
    );
    let nodes = screen.layout_nodes();
    let wrapper = nodes
        .iter()
        .find(|node| node.test_id.as_deref() == Some("profile-data-confirmation-action"))
        .expect("confirm wrapper");
    let confirm = nodes
        .iter()
        .find(|node| node.parent == wrapper.id)
        .expect("confirm button node");
    app.engine().control().dispatch_event(
        confirm.id,
        nsh_core::EventKind::Press,
        nsh_core::EventPayload::None,
    );
    app.settle();
    app.press_key("f7").expect("inspect call count");
    app.wait_for("text:Profile clear calls 1. Agent access patches []")
        .expect("one request in flight");
}

#[test]
fn profile_data_menu_names_the_unreachable_environment() {
    let _fixture = super::sh_keys::NSH_FIXTURES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut app = tall_browser(BrowserHost::Ready, Scenario::Default);
    app.wait_for("Server browser available").expect("connected");
    app.press_key("f3").expect("disconnect host");
    app.press("role:button[Work profile options]")
        .expect("open menu");
    app.wait_for("Connect to Fake host, or switch it off in Connections to clear profile data.")
        .expect("show the blocking host");
}

#[test]
fn profile_data_menu_names_the_host_that_requires_permission() {
    let _fixture = super::sh_keys::NSH_FIXTURES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut app = tall_browser(BrowserHost::Restricted, Scenario::Default);
    app.wait_for("This connection does not allow browser previews.")
        .expect("connect without preview permission");
    app.press("role:button[Work profile options]")
        .expect("open menu");
    app.wait_for("Permission to clear profile data is required on Fake host.")
        .expect("show the missing permission and host");
    for label in ["Clear cookies and cache", "Remove profile and data"] {
        let item = format!("role:menuitem[{label}]");
        assert_eq!(app.screen().matches(&item), Ok(true));
        assert_eq!(app.screen().press_target(&item), Ok(None));
    }
}

#[test]
fn profile_data_menu_disables_clear_and_removal_without_a_browser() {
    let mut app = tall_browser(BrowserHost::Unavailable, Scenario::Default);
    app.wait_for("Browser unavailable").expect("connect");
    app.press("role:button[Work profile options]")
        .expect("open menu");
    for label in ["Clear cookies and cache", "Remove profile and data"] {
        let item = format!("role:menuitem[{label}]");
        assert!(app.screen().matches(&item).expect("menu item"));
        assert_eq!(
            app.screen().press_target(&item),
            Ok(None),
            "{label} must be disabled"
        );
    }
}

#[test]
fn profile_edit_controls_wait_for_settings_hydration() {
    let mut app = tall_browser(BrowserHost::Ready, Scenario::HeldHydration);
    app.wait_for("Server browser available").expect("connect");
    assert!(
        app.screen()
            .matches("role:button[Add profile]")
            .expect("add button")
    );
    assert_eq!(
        app.screen().press_target("role:button[Add profile]"),
        Ok(None)
    );
    app.press_key("f6").expect("finish hydration");
    app.wait_for("label:Rename Work profile")
        .expect("show saved profiles");
    assert!(
        app.screen()
            .press_target("role:button[Add profile]")
            .expect("add button")
            .is_some()
    );
}

#[test]
fn removal_disables_confirmation_when_the_browser_becomes_unavailable() {
    for (event, explanation) in [
        (
            "f5",
            "Connect to an environment with a server browser to clear profile data.",
        ),
        (
            "f3",
            "Connect to Fake host, or switch it off in Connections to clear profile data.",
        ),
    ] {
        let mut app = tall_browser(BrowserHost::Ready, Scenario::Default);
        app.wait_for("Server browser available").expect("connect");
        app.press("role:button[Work profile options]")
            .expect("open options");
        app.press("role:menuitem[Remove profile and data]")
            .expect("open removal");
        app.press_key(event).expect("make the browser unavailable");
        app.wait_for(explanation)
            .expect("explain unavailable action");
        assert_eq!(
            app.screen().press_target("role:button[Remove profile]"),
            Ok(None)
        );
    }
}

#[test]
fn interrupted_profile_data_actions_dismiss_the_confirmation() {
    for lost_reply in [false, true] {
        let mut app = tall_browser(BrowserHost::Ready, Scenario::HeldRemoval);
        app.wait_for("Server browser available").expect("connect");
        app.press("role:button[Work profile options]")
            .expect("open options");
        app.press("role:menuitem[Clear cookies and cache]")
            .expect("open clear");
        if lost_reply {
            app.press("role:button[Clear data]").expect("send clear");
            app.press_key("ctrl+shift+d").expect("drop reply");
            app.wait_for(UNKNOWN).expect("unknown delivery");
        } else {
            app.press_key("f5").expect("withdraw capability");
            app.press("role:button[Clear data]")
                .expect("try stale confirmation");
            app.wait_for("Connection or selection changed. Review and try again.")
                .expect("session refusal");
        }
        app.wait_for_gone("role:alertdialog", nsh_testing::WAIT)
            .expect("dismiss stale confirmation");
    }
}

#[test]
fn mounted_profile_follows_the_saved_name_and_labels() {
    let _fixture = super::sh_keys::NSH_FIXTURES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut app = tall_browser(BrowserHost::Ready, Scenario::Default);
    app.wait_for("label:Rename Work profile")
        .expect("original row");
    app.press_key("f4").expect("rename from another view");
    app.wait_for("role:button[Research options]")
        .expect("options follow the saved name");
    app.wait_for("label:Rename Research")
        .expect("editor label follows the saved name");
    assert_eq!(
        app.screen().input_text("label:Rename Research"),
        Ok(Some("Research"))
    );
}

#[test]
fn profile_menu_stays_open_while_saving_a_rename() {
    let mut app = tall_browser(BrowserHost::Ready, Scenario::Default);
    app.wait_for("Server browser available").expect("connect");
    let rename = "label:Rename Work profile";
    app.clear(rename).expect("clear name");
    app.type_text(rename, "Research").expect("edit name");
    app.press("role:button[Work profile options]")
        .expect("open edited profile menu");
    app.wait_for("role:menuitem[Clear cookies and cache]")
        .expect("menu stays open");
    assert_inspection(&mut app, "Profiles [\"Research\"");
    app.press("role:menuitem[Clear cookies and cache]")
        .expect("clear renamed profile");
    app.wait_for("Clear “Research”’s cookies and cache?")
        .expect("confirmation uses the new name");
}

#[test]
fn blank_and_unchanged_renames_do_not_start_a_device_save() {
    for unchanged in [false, true] {
        let mut app = tall_browser(BrowserHost::Ready, Scenario::Default);
        app.wait_for("Server browser available").expect("connect");
        let rename = "label:Rename Work profile";
        app.wait_for(rename).expect("profile editor");
        app.press_key("f6").expect("hold the next storage read");
        app.clear(rename).expect("clear name");
        app.type_text(rename, if unchanged { "Work profile\n" } else { "\n" })
            .expect("commit");
        assert_eq!(app.screen().input_text(rename), Ok(Some("Work profile")));
        assert!(!app.screen().shows("Saving browser settings…"));
        if !unchanged {
            // Leave with an empty draft too, to cover the pending-draft filter.
            app.clear(rename).expect("clear name again");
            app.press("role:button[General]").expect("leave settings");
        }
        app.press_key("f6").expect("release storage");
        assert_inspection(&mut app, "Profiles [\"Work profile\"");
    }
}

#[test]
fn profile_limit_has_a_reason_and_disables_blank_profile_creation() {
    let mut app = tall_browser(BrowserHost::Ready, Scenario::FullProfiles);
    app.wait_for("You’ve reached the profile limit")
        .expect("explain the limit");
    app.press("role:button[Add profile]")
        .expect("open profile menu");
    assert_eq!(
        app.screen().press_target("role:menuitem[Blank profile]"),
        Ok(None)
    );
}

#[test]
fn viewport_preset_menu_and_rotation_show_the_current_choices() {
    let mut app = tall_browser(BrowserHost::Ready, Scenario::Default);
    app.wait_for("Server browser available").expect("connect");
    app.press("role:button[Advanced]").expect("advanced");
    app.press("role:combobox[Default browser viewport]")
        .expect("open presets");
    app.wait_for("Standard").expect("preset group");
    app.wait_for("375 × 667").expect("preset dimensions");
    app.press("role:option[iPhone SE]").expect("choose preset");
    app.press("role:button[Rotate to landscape]")
        .expect("rotate portrait preset");
    app.wait_for("role:button[Rotate to portrait]")
        .expect("show reverse rotation");
    let width = "label:Default viewport width";
    app.clear(width).expect("clear width");
    app.type_text(width, "99999\n")
        .expect("submit invalid width");
    assert_eq!(app.screen().input_text(width), Ok(Some("667")));
    let height = "label:Default viewport height";
    app.clear(height).expect("clear height");
    app.type_text(height, "99999\n")
        .expect("submit invalid height");
    assert_eq!(app.screen().input_text(height), Ok(Some("375")));
    assert_inspection(
        &mut app,
        "viewport {\"_tag\":\"preset\",\"width\":667,\"height\":375",
    );
}

#[test]
fn changing_viewport_mode_discards_the_older_dimension_draft_on_leave() {
    let mut app = tall_browser(BrowserHost::Ready, Scenario::Default);
    app.wait_for("Server browser available").expect("connect");
    app.press("role:button[Advanced]").expect("advanced");
    let viewport = "role:combobox[Default browser viewport]";
    choose(&mut app, viewport, "iPhone SE");
    app.press_key("f6").expect("hold storage for mode change");
    let width = "label:Default viewport width";
    app.clear(width).expect("clear width");
    app.type_text(width, "420")
        .expect("draft a responsive width");
    assert!(!app.screen().shows("Saving browser settings…"));
    let reset = app
        .screen()
        .press_target("role:button[Reset default browser viewport to default]")
        .expect("reset selector")
        .expect("reset button");
    // Deliver Reset while the width is still focused, before the host reports blur.
    app.engine().control().dispatch_event(
        reset,
        nsh_core::EventKind::Press,
        nsh_core::EventPayload::None,
    );
    app.wait_for("Saving browser settings…")
        .expect("reset is waiting for storage");
    app.press("role:button[General]")
        .expect("leave before storage responds");
    app.press_key("f6").expect("release the first save");
    assert_inspection(&mut app, "viewport {\"_tag\":\"fill\"}");
}

/// The mini-player is mounted, so the row says what the setting does, in the web's words.
#[test]
fn floating_preview_copy_says_what_the_setting_does() {
    let mut app = tall_browser(BrowserHost::Ready, Scenario::Default);
    app.wait_for(
        "Show the floating preview when an agent opens a browser or device unless the agent says otherwise.",
    )
    .expect("the web's description");
    assert!(!app.screen().shows("text:/still in development/"));
}
