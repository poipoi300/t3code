//! SET-VOICE: Settings → Voice over a paired client, a scripted environment and a fake audio
//! host. No real microphone, speaker or cloud API is touched.

use crate::support::DESKTOP;
use futures::{FutureExt, channel::oneshot};
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::json;
use std::{cell::RefCell, rc::Rc};
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    platform::HostMicrophone,
    testing::{CallKind, environment::FakeEnvironment},
    types::EnvironmentId,
    voice::settings::environment_destination,
};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;
use t3_ui::{
    runtime::{Rt, host::Choice},
    screens::settings::shell,
    state::nav::{Navigator, Route, SettingsPage},
    theme,
};

const KEY: &str = "fixture-only-voice-key-1d9c";
const OPENAI: &str = r#"role:option[OpenAI via Workstation]"#;
const DESTINATION: &str = "role:combobox[Transcribe with]";

#[derive(Clone, Default, PartialEq)]
struct Setup {
    scopes: &'static [&'static str],
    /// Start with on-environment transcription chosen, so the model catalog loads.
    local: bool,
    /// Hold the key save until the test drops or answers it.
    hold_key: bool,
    download_conflict: bool,
    /// A model downloads: progress is polled. The clock is manual so time can be counted.
    downloading: bool,
    /// Microphone access was granted before the page opened.
    granted: bool,
    /// The saved order already names the USB microphone.
    saved_usb: bool,
}

#[derive(Clone, PartialEq, Props)]
struct VoiceFixtureProps {
    manage: bool,
    local: bool,
    hold_key: bool,
    download_conflict: bool,
    downloading: bool,
    granted: bool,
    saved_usb: bool,
    files: bool,
}

#[component]
fn VoiceFixture(props: VoiceFixtureProps) -> impl IntoElement {
    let setup = Setup {
        scopes: match (props.manage, props.files) {
            (true, true) => FILES,
            (true, false) => MANAGE,
            _ => OPERATE,
        },
        local: props.local,
        hold_key: props.hold_key,
        download_conflict: props.download_conflict,
        downloading: props.downloading,
        granted: props.granted,
        saved_usb: props.saved_usb,
    };
    theme::install(&theme::ThemeChoice::default());
    provide_context(Navigator::new(Route::Settings(SettingsPage::Voice)));
    let owner = Owner::current();
    let spawner: Spawner = Rc::new(move |future| {
        owner.run(|| {
            spawn(future);
        });
    });
    let server = FakeEnvironment::new("env", spawner.clone());
    server.set_label("Workstation");
    server.set_permissions(setup.scopes);
    server.edit_config(|config| {
        config["environment"]["label"] = json!("Workstation");
        config["environment"]["capabilities"]["voiceTranscription"] = json!(true);
        config["environment"]["capabilities"]["cloudVoiceTranscription"] = json!(true);
    });
    // Settings writes answer, and the server then pushes the saved settings, as it does.
    server.register("server.updateSettings", CallKind::Unary);
    server.reply("server.updateSettings", Ok(json!(null)));
    let mut config = json!(null);
    server.edit_config(|current| config = current.clone());
    let config_updates = server.stream_updates("subscribeServerConfig");
    let _ = config_updates
        .unbounded_send(json!({"version":1,"type":"snapshot","config":config.clone()}));
    on_key("ctrl+shift+s", move |_| {
        let mut settings = config["settings"].clone();
        settings["speechProjectCustomWords"] = json!([{"term":"Tauri","aliases":[]}]);
        let _ = config_updates.unbounded_send(
            json!({"version":1,"type":"settingsUpdated","payload":{"settings":settings}}),
        );
    });
    let audio = server.host_platform().clone();
    audio.hold_audio_playback();
    if setup.granted {
        audio.set_microphone_permission(Some(true));
    }
    audio.set_microphones(
        true,
        vec![
            HostMicrophone {
                device_id: "default".into(),
                label: "Default".into(),
            },
            HostMicrophone {
                device_id: "usb".into(),
                label: "USB Mic".into(),
            },
        ],
    );
    for _ in 0..4 {
        server.http_reply(
            "GET",
            "/api/voice/cloud/keys",
            Ok((200, json!({"openai":false,"xai":false,"openrouter":false}))),
        );
    }
    let held: Rc<RefCell<Option<oneshot::Sender<_>>>> = Rc::default();
    if setup.hold_key {
        *held.borrow_mut() = Some(server.defer_http("POST", "/api/voice/cloud/openai/key"));
    } else {
        server.http_reply(
            "POST",
            "/api/voice/cloud/openai/key",
            Ok((200, json!({"openai":true,"xai":false,"openrouter":false}))),
        );
    }
    let model = |id: &str, state: &str, active: bool| {
        json!({
            "id": id, "name": format!("Whisper {id}"), "description": "Fast model",
            "size": 75_000_000, "languages": ["en"], "accuracy": 0.9, "speed": 10,
            "recommended": true, "supportsStreaming": false, "supportsLanguageDetection": false,
            "supportsTranslation": false, "active": active, "state": state
        })
    };
    let (small_state, replies) = if setup.downloading {
        // Enough answers that a poll loop restarted by each progress update keeps going.
        ("downloading", 400)
    } else {
        ("downloadable", 8)
    };
    let mut models = vec![
        model("base", "installed", true),
        model("small", small_state, false),
    ];
    if setup.downloading {
        // A size the server could not report yet.
        let mut zero = model("zero", "downloading", false);
        zero["size"] = json!(0);
        zero["downloaded"] = json!(10);
        models.push(zero);
    }
    for reply in 0..replies {
        server.http_reply(
            "GET",
            "/api/voice/status",
            Ok((
                200,
                json!({
                    "supported": true, "state": "ready", "modelId": "base", "model": "Whisper base",
                    "size": 75_000_000, "supportsStreaming": false, "supportsTranslation": true,
                    "languages": ["en", "fr"], "supportsLanguageDetection": true,
                    "acceleration": "auto", "benchmarkTier": "accelerated",
                    "modelUnloadTimeout": "min_5", "gpuDevices": [],
                    "supportsModelLinking": true
                }),
            )),
        );
        server.http_reply(
            "GET",
            "/api/voice/models",
            Ok((
                200,
                // Each poll reports more of the download, as a real one does.
                json!({"models": models.iter().map(|model| {
                    let mut model = model.clone();
                    if model["state"] == "downloading" && model["size"] != json!(0) {
                        model["downloaded"] = json!(reply * 1_000_000);
                    }
                    model
                }).collect::<Vec<_>>()}),
            )),
        );
    }
    server.http_reply(
        "POST",
        "/api/voice/models/download",
        if setup.download_conflict {
            Ok((409, json!({"message":"Another download is running."})))
        } else {
            Ok((200, json!({})))
        },
    );

    server.http_reply(
        "POST",
        "/api/voice/models/link",
        Ok((400, json!({"message":"No model at that path."}))),
    );
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        server.platform(),
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let ready = signal(false);
    let pairing = client.clone();
    let pairing_input = server.pairing();
    let local = setup.local;
    let saved_usb = setup.saved_usb;
    spawner(
        async move {
            pairing.pair(pairing_input).await.expect("pair");
            pairing
                .composer_preferences()
                .load()
                .await
                .expect("client settings");
            let voice = pairing.voice_settings();
            voice.load_consent().await.expect("consent");
            if saved_usb {
                voice
                    .update_microphone_order(|_| {
                        vec![
                            t3_client::voice::settings::system_default_microphone(),
                            t3_client::voice::settings::device_microphone("usb", "USB Mic"),
                        ]
                    })
                    .await
                    .expect("saved order");
            }
            if local {
                voice
                    .choose_audio_destination(Some(environment_destination(EnvironmentId(
                        "env".into(),
                    ))))
                    .await
                    .expect("choose local");
            }
            ready.set(true);
        }
        .boxed_local(),
    );
    let result = signal(String::new());
    let checks = server.clone();
    let voice = client.clone();
    let audio_checks = audio.clone();
    on_key("ctrl+shift+u", move |_| {
        let keys = posts(&checks, "/api/voice/cloud/openai/key");
        let consent = voice.voice_settings().consent();
        let destination = consent
            .grant()
            .map(|grant| serde_json::to_value(&grant.destination).expect("json"));
        let order = voice.voice_settings().microphone_order();
        let polls = checks.http_calls("GET", "/api/voice/models").len();
        let shared = checks
            .calls("server.updateSettings")
            .iter()
            .filter_map(|call| {
                call["patch"]["speechProjectCustomWords"]
                    .as_array()
                    .cloned()
            })
            .map(|words| {
                words
                    .iter()
                    .filter_map(|word| word["term"].as_str().map(str::to_owned))
                    .collect::<Vec<_>>()
                    .join("+")
            })
            .collect::<Vec<_>>()
            .join(",");
        result.set(format!(
            "posts={} key-sent={} destination={} prompts={} order={} downloads={} cleanup={} polls={polls} opened={} stopped={} played={} shared={shared}",
            keys.len(),
            keys.iter().any(|body| body["key"] == KEY),
            destination.map_or("none".into(), |d| d["kind"]
                .as_str()
                .unwrap_or("?")
                .to_owned()
                + d.get("provider")
                    .and_then(|p| p.as_str())
                    .map_or("", |_| ":cloud")),
            audio_checks.microphone_permission_prompts(),
            order
                .iter()
                .map(t3_client::voice::settings::microphone_entry_key)
                .collect::<Vec<_>>()
                .join(","),
            posts(&checks, "/api/voice/models/download").len(),
            consent.cleanup.is_some(),
            audio_checks.opened_microphones().len(),
            audio_checks.stopped_audio(),
            audio_checks.played_audio().len(),
        ));
    });
    let drop_held = held.clone();
    on_key("ctrl+shift+d", move |_| {
        drop_held.borrow_mut().take();
    });
    // Drops the connection: the client reconnects on a new session.
    let reconnect = server.clone();
    let reconnecting = client.clone();
    let reconnect_spawner = spawner.clone();
    on_key("ctrl+shift+i", move |_| {
        reconnect.disconnect_sockets();
        let again = reconnecting.reconnect(&EnvironmentId("env".into()));
        reconnect_spawner(
            async move {
                let _ = again.await;
            }
            .boxed_local(),
        );
    });
    let feed = audio.clone();
    on_key("ctrl+shift+m", move |_| {
        // Twelve seconds of loud audio: the test keeps ten.
        feed.push_microphone_chunks((0..12).map(|_| Ok(Some(vec![0.5_f32; 16_000]))));
    });
    let deny = audio.clone();
    on_key("ctrl+shift+n", move |_| deny.deny_microphone_prompt());
    // The USB microphone is unplugged and the host does not announce it.
    let unplug = audio.clone();
    on_key("ctrl+shift+r", move |_| {
        unplug.swap_microphones_quietly(vec![HostMicrophone {
            device_id: "default".into(),
            label: "Default".into(),
        }]);
    });
    let gate = Rc::new(RefCell::new(None));
    let hold = (audio.clone(), gate.clone());
    on_key("ctrl+shift+h", move |_| {
        *hold.1.borrow_mut() = Some(hold.0.hold_microphone_open());
    });
    let release = gate.clone();
    on_key("ctrl+shift+g", move |_| {
        if let Some(gate) = release.borrow_mut().take() {
            let _ = gate.send(());
        }
    });
    // The session is replaced by one that may change settings but not operate.
    let narrow = server.clone();
    let narrowing = client.clone();
    let narrow_spawner = spawner.clone();
    on_key("ctrl+shift+o", move |_| {
        narrow.set_permissions(&["orchestration:read", "settings:write"]);
        narrow.disconnect_sockets();
        let again = narrowing.reconnect(&EnvironmentId("env".into()));
        narrow_spawner(
            async move {
                let _ = again.await;
            }
            .boxed_local(),
        );
    });
    // Leaves the settings page.
    let shown = signal(true);
    on_key("ctrl+shift+v", move |_| shown.set(false));
    provide_context(Rt::new(store, Rc::new(client.clone()), Choice::Client));
    let page = view()
        .flex_1()
        .child(when(move || ready.get(), || text("Fixture paired")))
        .child(text(move || result.get()))
        .child(when(
            move || shown.get(),
            move || untracked(|| shell::screen_for(SettingsPage::Voice, &client)),
        ));
    t3_ui::ui::toast::toast_provider(page, t3_ui::ui::toast::Position::BottomRight)
}

fn posts(server: &FakeEnvironment, path: &str) -> Vec<serde_json::Value> {
    server
        .http_calls("POST", path)
        .into_iter()
        .map(|(json, _)| json.unwrap_or_default())
        .collect()
}

fn start(setup: Setup) -> Headless {
    let mut config = EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        ..EngineConfig::new(Root::new::<VoiceFixture>(move || VoiceFixtureProps {
            manage: setup.scopes == MANAGE || setup.scopes == FILES,
            files: setup.scopes == FILES,
            local: setup.local,
            hold_key: setup.hold_key,
            download_conflict: setup.download_conflict,
            downloading: setup.downloading,
            granted: setup.granted,
            saved_usb: setup.saved_usb,
        }))
    };
    if setup.downloading {
        config.clock = nsh_core::time::Clock::manual(std::time::SystemTime::UNIX_EPOCH);
    }
    config.environment.os = nsh_core::platform::Os::Linux;
    config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    let mut app = Headless::start(config).expect("headless voice settings");
    app.wait_for("Fixture paired").expect("paired");
    app
}

fn check(app: &mut Headless, expected: &str) {
    for _ in 0..50 {
        app.settle();
        app.press_key("ctrl+shift+u").expect("check");
        app.settle();
        let texts = app.screen().texts();
        let report = texts.iter().find(|text| text.starts_with("posts="));
        if report.is_some_and(|report| {
            expected
                .split(' ')
                .all(|part| report.split(' ').any(|field| field == part))
        }) {
            return;
        }
        let _ = app.wait(std::time::Duration::from_millis(50));
    }
    panic!("{expected}\n{:?}", app.screen().texts());
}

const OPERATE: &[&str] = &["orchestration:read", "orchestration:operate"];
const MANAGE: &[&str] = &[
    "orchestration:read",
    "orchestration:operate",
    "settings:write",
];
const FILES: &[&str] = &[
    "orchestration:read",
    "orchestration:operate",
    "settings:write",
    "filesystem:read",
];

fn open_openai(app: &mut Headless) {
    app.wait_for(DESTINATION).expect("destination picker");
    app.press(DESTINATION).expect("open destinations");
    app.wait_for(OPENAI).expect("cloud choice");
    app.press(OPENAI).expect("choose OpenAI");
    app.wait_for("Use OpenAI for dictation?")
        .expect("consent dialog");
    app.wait_for("label:OpenAI API key").expect("key field");
}

#[test]
fn saving_an_openai_key_enables_it_after_the_environment_saved_it() {
    let mut app = start(Setup {
        scopes: MANAGE,
        ..Setup::default()
    });
    let secure = std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new()));
    let observed = secure.clone();
    app.observe(move |_, batch| {
        for item in &batch.items {
            if let nsh_core::MountItem::Input { id, config } = item {
                observed.lock().expect("inputs").insert(*id, config.secure);
            }
        }
    });
    open_openai(&mut app);
    let field = app.screen().id("label:OpenAI API key").expect("key field");
    assert_eq!(
        secure.lock().expect("inputs").get(&field),
        Some(&true),
        "the key field is masked"
    );
    assert!(app.screen().shows(
        "After you stop, Workstation sends your recording and vocabulary hints, including project names, to OpenAI."
    ));
    assert!(
        app.screen()
            .shows("Anyone with dictation access to Workstation can bill this key.")
    );
    app.type_text("label:OpenAI API key", KEY)
        .expect("type key");
    assert!(
        !app.screen().texts().iter().any(|text| text.contains(KEY)),
        "the key is never shown"
    );
    app.press("role:button[Save and enable]").expect("save");
    app.wait_for_gone(
        "Use OpenAI for dictation?",
        std::time::Duration::from_secs(5),
    )
    .expect("the dialog closes");
    check(&mut app, "posts=1 key-sent=true destination=cloud:cloud");
}

#[test]
fn a_url_is_refused_as_an_api_key() {
    let mut app = start(Setup {
        scopes: MANAGE,
        ..Setup::default()
    });
    open_openai(&mut app);
    app.type_text("label:OpenAI API key", "https://example.test/key")
        .expect("type a url");
    app.wait_for("Enter an API key, not a URL or secret reference.")
        .expect("the TS hint");
    assert_eq!(
        app.screen().enabled("role:button[Save and enable]"),
        Ok(false)
    );
    check(&mut app, "posts=0 key-sent=false destination=none");
}

#[test]
fn a_lost_key_save_says_it_may_not_have_applied_and_keeps_the_choice() {
    let mut app = start(Setup {
        scopes: MANAGE,
        hold_key: true,
        ..Setup::default()
    });
    open_openai(&mut app);
    app.type_text("label:OpenAI API key", KEY)
        .expect("type key");
    app.press("role:button[Save and enable]").expect("save");
    app.settle();
    app.press_key("ctrl+shift+d").expect("lose the answer");
    app.wait_for("Connection lost. The change may not have applied.")
        .expect("shared delivery wording");
    check(&mut app, "posts=1 key-sent=true destination=none");
}

#[test]
fn a_replaced_session_refuses_the_key_before_sending() {
    let mut app = start(Setup {
        scopes: MANAGE,
        ..Setup::default()
    });
    open_openai(&mut app);
    app.type_text("label:OpenAI API key", KEY)
        .expect("type key");
    app.press_key("ctrl+shift+i").expect("replace the session");
    app.settle();
    app.wait_for("role:button[Save and enable]")
        .expect("the dialog is back on the new session");
    app.press("role:button[Save and enable]").expect("save");
    app.wait_for("Connection or selection changed. Review and try again.")
        .expect("shared session wording");
    check(&mut app, "posts=0 key-sent=false destination=none");
}

#[test]
fn without_settings_access_the_key_cannot_be_added() {
    let mut app = start(Setup {
        scopes: OPERATE,
        ..Setup::default()
    });
    app.wait_for(DESTINATION).expect("destination picker");
    app.press(DESTINATION).expect("open destinations");
    app.wait_for(OPENAI).expect("cloud choice");
    app.press(OPENAI).expect("choose OpenAI");
    app.wait_for("Ask an administrator on Workstation to add an API key.")
        .expect("no key field");
    assert_eq!(app.screen().matches("label:OpenAI API key"), Ok(false));
    check(&mut app, "posts=0");
}

#[test]
fn the_microphone_test_asks_for_access_only_when_recording() {
    let mut app = start(Setup {
        scopes: MANAGE,
        ..Setup::default()
    });
    app.wait_for("role:button[Record]").expect("record button");
    check(&mut app, "prompts=0 order=default");
    app.press_key("ctrl+shift+m").expect("queue audio");
    app.press("role:button[Record]").expect("record");
    app.wait_for("role:button[Play recording]")
        .expect("ten seconds recorded");
    // Host playback reports no position, so only the length shows, never a stuck clock.
    assert!(app.screen().shows("0:10"));
    assert!(!app.screen().shows("0:00 / 0:10"));
    check(&mut app, "prompts=1 order=default,device:usb");
    app.press("role:button[Discard recording]")
        .expect("discard");
    app.wait_for("role:button[Record]").expect("back to idle");
    app.wait_for("USB Mic")
        .expect("the named microphone is listed");
    app.press("role:button[Move USB Mic up]").expect("move up");
    check(&mut app, "order=device:usb,default");
}

#[test]
fn a_refused_microphone_shows_the_permission_message() {
    let mut app = start(Setup {
        scopes: MANAGE,
        ..Setup::default()
    });
    app.wait_for("role:button[Record]").expect("record button");
    app.press_key("ctrl+shift+n").expect("refuse the prompt");
    app.press("role:button[Record]").expect("record");
    app.wait_for(
        "Microphone access is required for voice input. Allow access in your browser or system settings and try again.",
    )
    .expect("TS permission wording");
    check(&mut app, "prompts=1");
}

#[test]
fn models_download_on_the_chosen_environment() {
    let mut app = start(Setup {
        scopes: MANAGE,
        local: true,
        ..Setup::default()
    });
    app.wait_for("Whisper small").expect("model list");
    app.wait_for("Whisper base detects the language automatically.")
        .expect("language row");
    app.press("role:button[Download]").expect("download");
    check(&mut app, "downloads=1");
}

#[test]
fn a_refused_download_names_the_environment_message() {
    let mut app = start(Setup {
        scopes: MANAGE,
        local: true,
        download_conflict: true,
        ..Setup::default()
    });
    app.wait_for("Whisper small").expect("model list");
    app.press("role:button[Download]").expect("download");
    app.wait_for("Could not download the model")
        .expect("TS toast title");
    app.wait_for("Another download is running.")
        .expect("environment message");
    check(&mut app, "downloads=1");
}

#[test]
fn cleanup_is_a_separate_opt_in() {
    let mut app = start(Setup {
        scopes: MANAGE,
        ..Setup::default()
    });
    app.wait_for("role:switch[Clean up transcripts]")
        .expect("cleanup switch");
    assert_eq!(app.screen().matches("label:Correction cue"), Ok(false));
    app.press("role:switch[Clean up transcripts]")
        .expect("opt in");
    app.wait_for("label:Correction cue").expect("cleanup rows");
    check(&mut app, "cleanup=true");
}

#[test]
fn the_dictionary_adds_comma_separated_terms_once() {
    let mut app = start(Setup {
        scopes: MANAGE,
        ..Setup::default()
    });
    let field = "label:Add a word or phrase to the dictionary";
    app.wait_for(field).expect("dictionary field");
    app.type_text(field, "Tauri, tauri,  Bun  ").expect("type");
    app.press("role:button[Add]").expect("add");
    app.wait_for("role:button[Remove Tauri]")
        .expect("first term");
    app.wait_for("role:button[Remove Bun]")
        .expect("second term");
    assert_eq!(app.screen().matches("role:button[Remove tauri]"), Ok(false));
}

/// The report line once, without waiting: the clock stays where the test put it.
fn report(app: &mut Headless) -> String {
    app.press_key("ctrl+shift+u").expect("report");
    app.settle();
    app.screen()
        .texts()
        .into_iter()
        .find(|text| text.starts_with("posts="))
        .expect("report line")
        .to_owned()
}

fn field(report: &str, name: &str) -> usize {
    report
        .split(' ')
        .find_map(|part| part.strip_prefix(&format!("{name}=")))
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("{name} in {report}"))
}

#[test]
fn download_progress_is_polled_once_a_second() {
    let mut app = start(Setup {
        scopes: MANAGE,
        local: true,
        downloading: true,
        ..Setup::default()
    });
    app.wait_for("Whisper small").expect("model list");
    let before = field(&report(&mut app), "polls");
    app.wait(std::time::Duration::from_millis(3_000))
        .expect("three seconds pass");
    let polls = field(&report(&mut app), "polls") - before;
    assert!(
        (2..=4).contains(&polls),
        "VoiceSettingsPanel polls once a second while a model downloads: {polls} in 3 s"
    );
}

#[test]
fn a_model_without_a_known_size_shows_no_progress_yet() {
    let mut app = start(Setup {
        scopes: MANAGE,
        local: true,
        downloading: true,
        ..Setup::default()
    });
    app.wait_for("Whisper zero").expect("model list");
    app.wait_for("label:Whisper zero download progress")
        .expect("progress bar");
    assert!(app.screen().shows("0% downloaded"));
    assert!(
        !app.screen()
            .texts()
            .iter()
            .any(|text| text.contains("9223372036854775807")),
        "no division by a zero size"
    );
}

#[test]
fn refreshing_shows_a_microphone_that_went_away() {
    let mut app = start(Setup {
        scopes: MANAGE,
        granted: true,
        ..Setup::default()
    });
    app.wait_for("USB Mic").expect("the granted list names it");
    check(&mut app, "order=default,device:usb");
    assert!(!app.screen().shows("Not connected"));
    app.press_key("ctrl+shift+r").expect("unplug quietly");
    app.press("role:button[Refresh microphones]")
        .expect("refresh");
    app.wait_for("Not connected")
        .expect("the saved microphone is no longer connected");
}

#[test]
fn connection_stays_unknown_until_microphone_access() {
    let mut app = start(Setup {
        scopes: MANAGE,
        saved_usb: true,
        ..Setup::default()
    });
    app.wait_for("USB Mic").expect("the saved microphone");
    check(&mut app, "prompts=0 order=default,device:usb");
    let _ = app.wait(std::time::Duration::from_millis(200));
    assert!(
        !app.screen().shows("Not connected"),
        "device ids are hidden before access, so connection is unknown"
    );
}

#[test]
fn leaving_the_page_stops_the_recording_playing_back() {
    let mut app = start(Setup {
        scopes: MANAGE,
        ..Setup::default()
    });
    app.wait_for("role:button[Record]").expect("record button");
    app.press_key("ctrl+shift+m").expect("queue audio");
    app.press("role:button[Record]").expect("record");
    app.wait_for("role:button[Play recording]")
        .expect("recorded");
    app.press("role:button[Play recording]").expect("play");
    check(&mut app, "played=1 stopped=0");
    app.press_key("ctrl+shift+v").expect("leave the page");
    check(&mut app, "played=1 stopped=1");
}

#[test]
fn a_test_replaced_while_the_microphone_opens_never_opens_it() {
    let mut app = start(Setup {
        scopes: MANAGE,
        granted: true,
        ..Setup::default()
    });
    app.wait_for("USB Mic").expect("listed");
    app.press_key("ctrl+shift+h").expect("hold the open");
    app.press("role:button[Record]").expect("record");
    app.wait_for("Opening microphone…").expect("opening");
    // Another preferred microphone starts a new test (`key={selectedMicrophone}`).
    app.press("role:button[Move USB Mic up]").expect("move up");
    check(&mut app, "order=device:usb,default");
    app.wait_for("role:button[Record]").expect("a fresh test");
    app.press_key("ctrl+shift+g")
        .expect("the host finishes opening");
    let _ = app.wait(std::time::Duration::from_millis(200));
    check(&mut app, "opened=0");
}

#[test]
fn without_operate_access_the_dialog_asks_to_connect_and_saves_nothing() {
    let mut app = start(Setup {
        scopes: MANAGE,
        ..Setup::default()
    });
    open_openai(&mut app);
    app.type_text("label:OpenAI API key", KEY)
        .expect("type key");
    // `connected` needs operate access: the key field gives way to the TS notice.
    app.press_key("ctrl+shift+o").expect("narrow the session");
    app.wait_for("Connect to Workstation with dictation access to continue.")
        .expect("the TS notice");
    assert_eq!(app.screen().matches("label:OpenAI API key"), Ok(false));
    assert_eq!(
        app.screen().matches("role:button[Save and enable]"),
        Ok(false)
    );
    app.press_key("enter").expect("Enter submits nothing");
    let _ = app.wait(std::time::Duration::from_millis(300));
    assert!(
        !app.screen()
            .shows("Connection or selection changed. Review and try again."),
        "nothing was attempted"
    );
    check(&mut app, "posts=0 key-sent=false destination=none");
}

#[test]
fn a_jump_to_a_hidden_voice_row_focuses_its_fallback() {
    // Rows reveal a search target as they lay out, so the jump comes from another page, as in
    // SET-SEARCH.
    let mut app = crate::set_shell::start(DESKTOP, SettingsPage::General);
    app.wait_for("Notifications").expect("general page");
    app.type_text("role:combobox[Search settings]", "Transcription models")
        .expect("search");
    app.wait_for("role:option[Transcription models]")
        .expect("listed");
    app.clear_commands();
    app.press("role:option[Transcription models]")
        .expect("jump");
    app.wait_for("Route voice").expect("the voice page");
    // `searchTargetFallbacks`: with "Transcribe with" off, the models row is not shown.
    app.wait_until(
        "the destination row is focused",
        std::time::Duration::from_secs(3),
        |screen| {
            let Ok(target) = screen.id("id:voice-transcription-destination") else {
                return false;
            };
            screen
                .commands()
                .iter()
                .any(|(id, command)| *id == target && matches!(command, nsh_core::Command::Focus))
        },
    )
    .expect("focused the fallback");
}

#[test]
fn search_offers_only_the_voice_rows_this_page_shows() {
    let mut app = start(Setup {
        scopes: MANAGE,
        ..Setup::default()
    });
    app.wait_for(DESTINATION).expect("voice page");
    for (query, shown) in [
        ("Project dictionary", true),
        ("Cleanup model", false),
        ("Test model", false),
    ] {
        app.type_text("role:combobox[Search settings]", query)
            .expect("search");
        let _ = app.wait(std::time::Duration::from_millis(100));
        assert_eq!(
            app.screen().matches(&format!("role:option[{query}]")),
            Ok(shown),
            "{query}"
        );
        app.press("role:button[Clear settings search]")
            .expect("clear");
    }
}

#[test]
fn the_shared_dictionary_saves_to_the_environment() {
    let mut app = start(Setup {
        scopes: MANAGE,
        ..Setup::default()
    });
    // "All projects across All environments": the environment-wide dictionary.
    app.wait_for("Shared dictionary")
        .expect("shared dictionary row");
    assert!(
        app.screen()
            .shows("Used by everyone who dictates on this environment.")
    );
    let field = "label:Add a word or phrase to the shared dictionary";
    app.type_text(field, "Tauri").expect("type");
    app.press_key("enter").expect("add");
    check(&mut app, "shared=Tauri");
    app.press_key("ctrl+shift+s")
        .expect("the server pushes the saved settings");
    app.wait_for("role:button[Remove Tauri]")
        .expect("listed from the server");
}

#[test]
fn microphones_reorder_by_dragging_the_grip() {
    let mut app = start(Setup {
        scopes: MANAGE,
        granted: true,
        ..Setup::default()
    });
    app.wait_for("USB Mic").expect("listed");
    check(&mut app, "order=default,device:usb");
    app.drag(
        "id:microphone-grip-device:usb",
        nsh_core::geometry::point(px(0.0), px(-40.0)),
    )
    .expect("drag up one row");
    check(&mut app, "order=device:usb,default");
}

#[test]
fn a_failed_link_keeps_the_typed_path() {
    let mut app = start(Setup {
        scopes: FILES,
        local: true,
        ..Setup::default()
    });
    let field = "label:Path to a model file or folder already on this environment";
    app.wait_for(field).expect("link form");
    app.type_text(field, "/models/whisper.bin").expect("type");
    app.press("role:button[Use existing]").expect("link");
    app.wait_for("Could not use a model from that path")
        .expect("the failure");
    assert_eq!(
        app.screen().input_text(field),
        Ok(Some("/models/whisper.bin")),
        "the path stays for another try"
    );
}
