//! Voice settings service: consent, cloud keys, model changes, and the microphone test, over a
//! scripted environment and a fake audio host (no real device or cloud API is touched).
#![cfg(feature = "testing")]
#![allow(clippy::unwrap_used)]

use futures::{channel::oneshot, executor::LocalPool, task::LocalSpawnExt};
use serde_json::json;
use std::{cell::RefCell, rc::Rc};
use t3_client::{
    ClientError, ClientStore,
    composition::{ClientRuntime, Spawner},
    persistence::{
        ImportedRecord, Record, read_mobile_document, read_mobile_secure, read_web_storage,
    },
    platform::{HostMicrophone, MicrophoneError, Storage, StorageArea, StorageKey, StorageWrite},
    testing::environment::{EnvironmentPlatform, FakeEnvironment},
    types::EnvironmentId,
    voice::{
        consent::AudioChoice,
        service::{
            MICROPHONE_DISCONNECTED, MICROPHONE_NO_AUDIO, MICROPHONE_NOT_FOUND,
            MICROPHONE_PERMISSION_ERROR, MICROPHONE_RECORDING_FAILED, MICROPHONE_TEST_UNAVAILABLE,
            MicrophoneTestError, SpeechModelChange,
        },
        settings::{
            LOOPBACK_SECONDS, device_microphone, environment_destination, fixed_cloud_destination,
            microphone_entry_key, move_microphone, system_default_microphone,
        },
    },
};
use t3_contracts::{
    orchestration_v2::OrchestrationV2CreationSource,
    secret_reference::{SecretProviderId, SecretReference},
    settings::VoiceTranscriptionDestinationMember2Provider as Fixed,
    settings_secret_value::SettingsSecretValue,
    speech::CloudSpeechProvider,
};

const SECRET: &str = "fixture-only-voice-key-7f3a";
const OPERATE: &[&str] = &["orchestration:read", "orchestration:operate"];
const MANAGE: &[&str] = &[
    "orchestration:read",
    "orchestration:operate",
    "settings:write",
];

struct Harness {
    pool: LocalPool,
    server: FakeEnvironment,
    runtime: ClientRuntime<EnvironmentPlatform>,
}

impl Harness {
    fn new(scopes: &[&str]) -> Self {
        let mut harness = Self::unloaded(scopes);
        let voice = harness.runtime.voice_settings();
        harness
            .pool
            .run_until(voice.load_consent())
            .expect("consent");
        harness
    }

    /// Paired, with client settings loaded but consent not read yet.
    fn unloaded(scopes: &[&str]) -> Self {
        let pool = LocalPool::new();
        let handle = pool.spawner();
        let spawner: Spawner = Rc::new(move |task| {
            let _ = handle.spawn_local(task);
        });
        let server = FakeEnvironment::new("env", spawner.clone());
        server.set_permissions(scopes);
        server.edit_config(|config| {
            config["environment"]["capabilities"]["voiceTranscription"] = json!(true);
            config["environment"]["capabilities"]["cloudVoiceTranscription"] = json!(true);
        });
        let runtime = ClientRuntime::new(
            server.platform(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawner,
        );
        let mut harness = Self {
            pool,
            server,
            runtime,
        };
        let pair = harness.runtime.pair(harness.server.pairing());
        harness.pool.run_until(pair).expect("pair");
        harness.pool.run_until_stalled();
        let preferences = harness.runtime.composer_preferences();
        harness
            .pool
            .run_until(preferences.load())
            .expect("client settings");
        harness
    }

    /// Stores what an import of the old app's storage would have written.
    fn import(&mut self, records: Vec<ImportedRecord>) {
        let platform = self.server.host_platform().clone();
        for imported in records {
            let write = StorageWrite {
                key: imported.record.key(),
                value: Some(imported.record.encode().unwrap()),
            };
            self.run(platform.write(imported.area, vec![write]))
                .unwrap();
        }
    }

    fn run<T>(&mut self, future: impl std::future::Future<Output = T>) -> T {
        self.pool.run_until(future)
    }

    fn env() -> EnvironmentId {
        EnvironmentId("env".into())
    }

    fn posts(&self, path: &str) -> Vec<serde_json::Value> {
        self.server
            .http_calls("POST", path)
            .into_iter()
            .map(|(json, _)| json.unwrap_or_default())
            .collect()
    }
}

fn grant_destination(choice: &AudioChoice) -> Option<serde_json::Value> {
    match choice {
        AudioChoice::Granted(grant) => {
            Some(serde_json::to_value(&grant.destination).expect("destination json"))
        }
        _ => None,
    }
}

#[test]
fn audio_choice_keeps_off_apart_from_never_chosen_and_new_grants_get_new_ids() {
    let mut h = Harness::new(OPERATE);
    let voice = h.runtime.voice_settings();
    assert_eq!(voice.consent().audio, AudioChoice::Unset);
    h.run(voice.choose_audio_destination(None)).unwrap();
    assert_eq!(voice.consent().audio, AudioChoice::Off);
    let local = environment_destination(Harness::env());
    h.run(voice.choose_audio_destination(Some(local.clone())))
        .unwrap();
    let first = voice.consent().grant().unwrap().id.clone();
    h.run(voice.choose_audio_destination(Some(local))).unwrap();
    assert_ne!(voice.consent().grant().unwrap().id, first);
    let destination = voice.destination();
    assert_eq!(destination.environment_id, Some(Harness::env()));
    assert!(
        destination.prepared,
        "a connected environment that can transcribe"
    );

    // A second runtime over the same storage reads the same choice back.
    let again = ClientRuntime::new(
        h.server.platform(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        Rc::new(|_| {}),
    );
    let reread = again.voice_settings();
    h.run(reread.load_consent()).unwrap();
    assert_eq!(reread.consent().audio, voice.consent().audio);
}

#[test]
fn transcript_cleanup_is_its_own_grant() {
    let mut h = Harness::new(OPERATE);
    let voice = h.runtime.voice_settings();
    h.run(voice.choose_audio_destination(None)).unwrap();
    h.run(voice.choose_transcript_cleanup(true)).unwrap();
    assert!(voice.consent().cleanup.is_some());
    assert_eq!(voice.consent().audio, AudioChoice::Off);
    h.run(voice.choose_transcript_cleanup(false)).unwrap();
    assert_eq!(voice.consent().cleanup, None);
    assert_eq!(voice.consent().audio, AudioChoice::Off);
}

#[test]
fn saving_a_key_enables_the_cloud_choice_only_after_the_environment_saved_it() {
    let mut h = Harness::new(MANAGE);
    let voice = h.runtime.voice_settings();
    let local = environment_destination(Harness::env());
    h.run(voice.choose_audio_destination(Some(local.clone())))
        .unwrap();
    let binding = voice.bind(&Harness::env()).unwrap();
    let cloud = fixed_cloud_destination(Harness::env(), Fixed::Openai);

    let reply = h.server.defer_http("POST", "/api/voice/cloud/openai/key");
    let save = voice.set_cloud_key(
        &binding,
        CloudSpeechProvider::Openai,
        Some(SettingsSecretValue::Literal(SECRET.into())),
        Some(cloud.clone()),
    );
    let done = Rc::new(RefCell::new(None));
    let slot = done.clone();
    h.pool
        .spawner()
        .spawn_local(async move { *slot.borrow_mut() = Some(save.await) })
        .unwrap();
    h.pool.run_until_stalled();
    assert_eq!(
        grant_destination(&voice.consent().audio),
        Some(serde_json::to_value(&local).unwrap()),
        "the previous choice applies while the save is in flight"
    );
    // `setCloudKey` answers `HttpApiSchema.NoContent`: 204 with an empty body.
    reply.send(Ok((204, json!(null)))).unwrap();
    h.pool.run_until_stalled();
    assert!(matches!(done.borrow_mut().take(), Some(Ok(()))));
    assert_eq!(
        grant_destination(&voice.consent().audio),
        Some(serde_json::to_value(&cloud).unwrap())
    );
    assert_eq!(
        h.posts("/api/voice/cloud/openai/key"),
        vec![json!({"key": SECRET})]
    );

    // `HttpApiSchema.NoContent` is the only declared success: a `200` is not a saved key.
    h.run(voice.choose_audio_destination(Some(local.clone())))
        .unwrap();
    h.server.http_reply(
        "POST",
        "/api/voice/cloud/openai/key",
        Ok((200, json!(null))),
    );
    let error = h
        .run(voice.set_cloud_key(
            &binding,
            CloudSpeechProvider::Openai,
            Some(SettingsSecretValue::Literal(SECRET.into())),
            Some(cloud),
        ))
        .unwrap_err();
    assert!(matches!(error, ClientError::DeliveryUnknown), "{error:?}");
    assert_eq!(
        grant_destination(&voice.consent().audio),
        Some(serde_json::to_value(&local).unwrap()),
        "the previous choice still applies"
    );
}

#[test]
fn a_rejected_key_keeps_the_previous_choice_and_never_echoes_the_key() {
    let mut h = Harness::new(MANAGE);
    let voice = h.runtime.voice_settings();
    let local = environment_destination(Harness::env());
    h.run(voice.choose_audio_destination(Some(local.clone())))
        .unwrap();
    let binding = voice.bind(&Harness::env()).unwrap();
    h.server.http_reply(
        "POST",
        "/api/voice/cloud/xai/key",
        Ok((400, json!({"message":"Invalid key."}))),
    );
    let error = h
        .run(voice.set_cloud_key(
            &binding,
            CloudSpeechProvider::Xai,
            Some(SettingsSecretValue::Literal(SECRET.into())),
            Some(fixed_cloud_destination(Harness::env(), Fixed::Xai)),
        ))
        .unwrap_err();
    assert!(!format!("{error} {error:?}").contains(SECRET));
    assert_eq!(
        grant_destination(&voice.consent().audio),
        Some(serde_json::to_value(&local).unwrap())
    );
}

#[test]
fn a_lost_answer_is_delivery_unknown_and_is_never_resent() {
    let mut h = Harness::new(MANAGE);
    let voice = h.runtime.voice_settings();
    h.run(voice.choose_audio_destination(None)).unwrap();
    let binding = voice.bind(&Harness::env()).unwrap();
    let reply = h.server.defer_http("POST", "/api/voice/cloud/openai/key");
    drop(reply);
    let error = h
        .run(voice.set_cloud_key(
            &binding,
            CloudSpeechProvider::Openai,
            Some(SettingsSecretValue::Literal(SECRET.into())),
            Some(fixed_cloud_destination(Harness::env(), Fixed::Openai)),
        ))
        .unwrap_err();
    assert!(matches!(error, ClientError::DeliveryUnknown));
    assert_eq!(
        error.to_string(),
        "Connection lost. The change may not have applied."
    );
    assert_eq!(h.posts("/api/voice/cloud/openai/key").len(), 1);
    assert_eq!(voice.consent().audio, AudioChoice::Off);
}

#[test]
fn a_replaced_session_refuses_before_sending() {
    let mut h = Harness::new(MANAGE);
    let voice = h.runtime.voice_settings();
    let binding = voice.bind(&Harness::env()).unwrap();
    h.runtime
        .client(&Harness::env())
        .unwrap()
        .session()
        .unwrap()
        .invalidate();
    let error = h
        .run(voice.change_model(&binding, SpeechModelChange::Select("small".into())))
        .unwrap_err();
    assert!(matches!(error, ClientError::SessionChanged));
    assert_eq!(
        error.to_string(),
        "Connection or selection changed. Review and try again."
    );
    let key = h
        .run(voice.set_cloud_key(&binding, CloudSpeechProvider::Openai, None, None))
        .unwrap_err();
    assert!(matches!(key, ClientError::SessionChanged));
    assert!(h.server.all_http_calls().is_empty(), "nothing was sent");
}

#[test]
fn writes_need_settings_access_and_linking_needs_file_access() {
    let mut h = Harness::new(OPERATE);
    let voice = h.runtime.voice_settings();
    let binding = voice.bind(&Harness::env()).unwrap();
    let error = h
        .run(voice.set_cloud_key(
            &binding,
            CloudSpeechProvider::Openai,
            Some(SettingsSecretValue::Literal(SECRET.into())),
            None,
        ))
        .unwrap_err();
    assert!(matches!(error, ClientError::PermissionDenied { .. }));

    let mut h = Harness::new(MANAGE);
    let voice = h.runtime.voice_settings();
    let binding = voice.bind(&Harness::env()).unwrap();
    let error = h
        .run(voice.change_model(&binding, SpeechModelChange::Link("/models".into())))
        .unwrap_err();
    assert!(matches!(error, ClientError::PermissionDenied { .. }));
    assert!(h.server.all_http_calls().is_empty());
}

#[test]
fn a_secret_reference_is_saved_as_a_reference_and_removal_sends_null() {
    let mut h = Harness::new(MANAGE);
    let voice = h.runtime.voice_settings();
    let binding = voice.bind(&Harness::env()).unwrap();
    let reference = SecretReference {
        provider: SecretProviderId("vault".into()),
        reference: "op://Private/OpenRouter/credential".into(),
    };
    for _ in 0..2 {
        h.server.http_reply(
            "POST",
            "/api/voice/cloud/openrouter/key",
            Ok((204, json!(null))),
        );
    }
    h.run(voice.set_cloud_key(
        &binding,
        CloudSpeechProvider::Openrouter,
        Some(SettingsSecretValue::Reference(reference)),
        None,
    ))
    .unwrap();
    h.run(voice.set_cloud_key(&binding, CloudSpeechProvider::Openrouter, None, None))
        .unwrap();
    assert_eq!(
        h.posts("/api/voice/cloud/openrouter/key"),
        vec![
            json!({"key":{"provider":"vault","reference":"op://Private/OpenRouter/credential"}}),
            json!({"key":null}),
        ]
    );
    assert_eq!(
        voice.consent().audio,
        AudioChoice::Unset,
        "removal leaves the choice"
    );
}

#[test]
fn model_changes_post_once_and_surface_the_environment_message() {
    let mut h = Harness::new(&[
        "orchestration:read",
        "orchestration:operate",
        "settings:write",
        "filesystem:read",
    ]);
    let voice = h.runtime.voice_settings();
    let binding = voice.bind(&Harness::env()).unwrap();
    let models = json!({"models":[]});
    let status = json!({"supported":false,"reason":"No GPU"});
    let cases = [
        (
            SpeechModelChange::Download("small".into()),
            "/api/voice/models/download",
            json!({"modelId":"small"}),
        ),
        (
            SpeechModelChange::Select("small".into()),
            "/api/voice/models/select",
            json!({"modelId":"small"}),
        ),
        (
            SpeechModelChange::CancelDownload("small".into()),
            "/api/voice/models/cancel",
            json!({"modelId":"small"}),
        ),
        (
            SpeechModelChange::Remove("small".into()),
            "/api/voice/models/remove",
            json!({"modelId":"small"}),
        ),
        (
            SpeechModelChange::Link("  /models/ggml.bin ".into()),
            "/api/voice/models/link",
            json!({"path":"/models/ggml.bin"}),
        ),
        (
            SpeechModelChange::Acceleration("cpu".into()),
            "/api/voice/acceleration",
            json!({"acceleration":"cpu"}),
        ),
        (
            SpeechModelChange::UnloadTimeout(serde_json::from_value(json!("min_5")).unwrap()),
            "/api/voice/model-unload-timeout",
            json!({"timeout":"min_5"}),
        ),
    ];
    for (change, path, body) in cases {
        // Each route declares its answer: the model list, or the speech status.
        let answer = if path.starts_with("/api/voice/models/") {
            &models
        } else {
            &status
        };
        h.server.http_reply("POST", path, Ok((200, answer.clone())));
        h.run(voice.change_model(&binding, change.clone())).unwrap();
        assert_eq!(h.posts(path), vec![body.clone()], "{path}");
        // An answer that is not the declared one may still have been applied, so it is never
        // reported as done.
        for wrong in [(204, json!(null)), (200, json!(null))] {
            h.server.http_reply("POST", path, Ok(wrong));
            let error = h
                .run(voice.change_model(&binding, change.clone()))
                .unwrap_err();
            assert!(
                matches!(error, ClientError::DeliveryUnknown),
                "{path}: {error:?}"
            );
        }
        assert_eq!(h.posts(path).len(), 3, "{path}: each sent once");
    }
    h.server.http_reply(
        "POST",
        "/api/voice/models/download",
        Ok((409, json!({"message":"Another download is running."}))),
    );
    let error = h
        .run(voice.change_model(&binding, SpeechModelChange::Download("large".into())))
        .unwrap_err();
    assert_eq!(error.to_string(), "Another download is running.");
    assert_eq!(h.posts("/api/voice/models/download").len(), 4);
    let empty = h
        .run(voice.change_model(&binding, SpeechModelChange::Link("   ".into())))
        .unwrap_err();
    assert!(matches!(empty, ClientError::InvalidPayload(_)));
}

#[test]
fn the_catalog_reads_status_and_models_with_benchmarks() {
    let mut h = Harness::new(OPERATE);
    let voice = h.runtime.voice_settings();
    h.server.http_reply(
        "GET",
        "/api/voice/status",
        Ok((200, json!({"supported":false,"reason":"No GPU"}))),
    );
    h.server.http_reply(
        "GET",
        "/api/voice/models?benchmarks=1",
        Ok((200, json!({"models":[]}))),
    );
    let (status, models) = h.run(voice.speech_catalog(&Harness::env(), true)).unwrap();
    assert!(matches!(
        status,
        t3_contracts::speech::EnvironmentSpeechStatus::Unsupported(_)
    ));
    assert!(models.models.is_empty());
    let calls: Vec<_> = h
        .server
        .all_http_calls()
        .into_iter()
        .map(|(method, path, ..)| format!("{method} {path}"))
        .collect();
    assert!(calls.contains(&"GET /api/voice/models?benchmarks=1".to_owned()));
}

fn microphones() -> Vec<HostMicrophone> {
    vec![
        HostMicrophone {
            device_id: "default".into(),
            label: "Default".into(),
        },
        HostMicrophone {
            device_id: "usb".into(),
            label: "USB Mic".into(),
        },
    ]
}

#[test]
fn listing_microphones_never_prompts_and_learns_names_only_after_access() {
    let mut h = Harness::new(OPERATE);
    let audio = h.server.host_platform().clone();
    audio.set_microphones(true, microphones());
    let voice = h.runtime.voice_settings();
    h.run(voice.refresh_microphones());
    assert_eq!(audio.microphone_permission_prompts(), 0);
    assert!(voice.microphones().iter().all(|m| m.device_id.is_empty()));
    assert_eq!(voice.microphone_order(), vec![system_default_microphone()]);

    audio.push_microphone_chunks([Ok(Some(vec![0.25; 1_600])), Ok(None)]);
    let (_stop, stopped) = oneshot::channel::<()>();
    let _ = h.run(voice.record_microphone_test(String::new(), stopped, |_, _| {}));
    assert_eq!(audio.microphone_permission_prompts(), 1);
    assert_eq!(audio.opened_microphones(), vec![String::new()]);
    assert_eq!(
        voice.microphone_order(),
        vec![
            system_default_microphone(),
            device_microphone("usb", "USB Mic")
        ],
        "a newly named microphone goes right below System default"
    );
}

#[test]
fn microphone_order_is_left_alone_until_client_settings_load() {
    let mut h = Harness::new(OPERATE);
    let voice = h.runtime.voice_settings();
    let key = microphone_entry_key(&system_default_microphone());
    h.run(voice.update_microphone_order(|order| {
        let mut next = order.to_vec();
        next.insert(0, device_microphone("usb", "USB Mic"));
        next
    }))
    .unwrap();
    assert_eq!(
        voice.microphone_order()[0],
        device_microphone("usb", "USB Mic")
    );
    h.run(voice.update_microphone_order(move |order| move_microphone(order, &key, -1)))
        .unwrap();
    assert_eq!(voice.microphone_order()[0], system_default_microphone());

    let unloaded = ClientRuntime::new(
        h.server.platform(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        Rc::new(|_| {}),
    );
    let early = unloaded.voice_settings();
    assert!(
        !early.client_settings_hydrated(),
        "this runtime never loaded"
    );
    h.run(early.update_microphone_order(|_| vec![device_microphone("x", "X")]))
        .unwrap();
    let reread = ClientRuntime::new(
        h.server.platform(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        Rc::new(|_| {}),
    );
    h.run(reread.composer_preferences().load()).unwrap();
    assert_eq!(
        reread.voice_settings().microphone_order()[0],
        system_default_microphone(),
        "an unloaded runtime never overwrote the saved order"
    );
}

#[test]
fn the_test_recording_stops_at_ten_seconds_and_meters_at_most_once_per_chunk() {
    let mut h = Harness::new(OPERATE);
    let audio = h.server.host_platform().clone();
    audio.set_microphones(true, microphones());
    audio.set_microphone_permission(Some(true));
    // Twelve one-second chunks: the recording keeps ten seconds and ignores the rest.
    audio.push_microphone_chunks((0..12).map(|_| Ok(Some(vec![0.5; 16_000]))));
    let voice = h.runtime.voice_settings();
    let levels = Rc::new(RefCell::new(Vec::new()));
    let seen = levels.clone();
    let (_stop, stopped) = oneshot::channel();
    let result = h
        .run(
            voice.record_microphone_test("usb".into(), stopped, move |level, elapsed| {
                seen.borrow_mut().push((level, elapsed))
            }),
        )
        .unwrap();
    let recording = result.recording.unwrap();
    assert_eq!(recording.duration, f64::from(LOOPBACK_SECONDS));
    assert_eq!(
        recording.wav.len(),
        44 + 16_000 * 2 * LOOPBACK_SECONDS as usize
    );
    assert_eq!(result.error, None);
    let levels = levels.borrow();
    assert_eq!(
        levels.len(),
        10,
        "one update per chunk, none after the limit"
    );
    assert!(levels.iter().all(|(level, _)| (0.0..=1.0).contains(level)));
    assert!(
        levels.last().unwrap().0 > 0.9,
        "a loud input reads near full scale"
    );
    assert_eq!(audio.opened_microphones(), vec!["usb".to_owned()]);
    assert_eq!(
        audio.microphone_capture_stops(),
        1,
        "the device was released"
    );
}

#[test]
fn microphone_test_failures_use_the_web_wording() {
    let mut h = Harness::new(OPERATE);
    let audio = h.server.host_platform().clone();
    let voice = h.runtime.voice_settings();
    let record = |h: &mut Harness| {
        let (_stop, stopped) = oneshot::channel();
        h.run(voice.record_microphone_test(String::new(), stopped, |_, _| {}))
    };

    assert_eq!(
        record(&mut h).unwrap_err(),
        MicrophoneTestError(MICROPHONE_TEST_UNAVAILABLE)
    );
    audio.set_microphones(true, microphones());
    audio.deny_microphone_prompt();
    assert_eq!(
        record(&mut h).unwrap_err(),
        MicrophoneTestError(MICROPHONE_PERMISSION_ERROR)
    );
    audio.set_microphone_permission(Some(true));
    audio.fail_microphone_open(MicrophoneError::NotFound);
    assert_eq!(
        record(&mut h).unwrap_err(),
        MicrophoneTestError(MICROPHONE_NOT_FOUND)
    );
    audio.push_microphone_chunks([
        Ok(Some(vec![0.1; 800])),
        Err(MicrophoneError::Failed("usb glitch".into())),
    ]);
    assert_eq!(
        record(&mut h).unwrap_err(),
        MicrophoneTestError(MICROPHONE_RECORDING_FAILED)
    );
    audio.push_microphone_chunks([Ok(Some(vec![0.1; 800])), Ok(None)]);
    let ended = record(&mut h).unwrap();
    assert_eq!(ended.error, Some(MICROPHONE_DISCONNECTED));
    assert!(ended.recording.is_some());
    audio.push_microphone_chunks([Ok(None)]);
    assert_eq!(
        record(&mut h).unwrap_err(),
        MicrophoneTestError(MICROPHONE_NO_AUDIO)
    );
}

/// A stop that arrives together with audio wins: the abandoned test reports no level for it,
/// so a page that started another test never sees the old one's meter.
#[test]
fn a_stop_that_arrives_with_a_chunk_reports_no_level_for_it() {
    let mut h = Harness::new(OPERATE);
    let audio = h.server.host_platform().clone();
    audio.set_microphones(true, microphones());
    audio.set_microphone_permission(Some(true));
    let feed = audio.live_microphone();
    let voice = h.runtime.voice_settings();
    let (stop, stopped) = oneshot::channel::<()>();
    let levels = Rc::new(RefCell::new(0));
    let counted = levels.clone();
    let test = voice.record_microphone_test(String::new(), stopped, move |_, _| {
        *counted.borrow_mut() += 1;
    });
    h.pool
        .spawner()
        .spawn_local(async move {
            let _ = test.await;
        })
        .unwrap();
    feed.unbounded_send(Ok(Some(vec![0.2; 1_600]))).unwrap();
    h.pool.run_until_stalled();
    assert_eq!(*levels.borrow(), 1);
    feed.unbounded_send(Ok(Some(vec![0.2; 1_600]))).unwrap();
    drop(stop);
    h.pool.run_until_stalled();
    assert_eq!(*levels.borrow(), 1, "no level after the stop");
}

/// A stop that arrives as the device finishes opening wins: the device is not used.
#[test]
fn a_stop_that_arrives_with_the_open_device_never_records() {
    let mut h = Harness::new(OPERATE);
    let audio = h.server.host_platform().clone();
    audio.set_microphones(true, microphones());
    audio.set_microphone_permission(Some(true));
    audio.push_microphone_chunks([Ok(Some(vec![0.2; 1_600]))]);
    let gate = audio.hold_microphone_open();
    let voice = h.runtime.voice_settings();
    let (stop, stopped) = oneshot::channel::<()>();
    let done = Rc::new(RefCell::new(None));
    let slot = done.clone();
    let test = voice.record_microphone_test(String::new(), stopped, |_, _| {});
    h.pool
        .spawner()
        .spawn_local(async move { *slot.borrow_mut() = Some(test.await) })
        .unwrap();
    h.pool.run_until_stalled();
    gate.send(()).unwrap();
    stop.send(()).unwrap();
    h.pool.run_until_stalled();
    let result = done.borrow_mut().take().unwrap().unwrap();
    assert!(result.recording.is_none() && result.error.is_none());
    assert!(audio.opened_microphones().is_empty(), "never opened");
}

#[test]
fn stopping_or_dropping_the_test_releases_the_microphone() {
    let mut h = Harness::new(OPERATE);
    let audio = h.server.host_platform().clone();
    audio.set_microphones(true, microphones());
    audio.set_microphone_permission(Some(true));
    let feed = audio.live_microphone();
    let voice = h.runtime.voice_settings();
    let (stop, stopped) = oneshot::channel();
    let done = Rc::new(RefCell::new(None));
    let slot = done.clone();
    let test = voice.record_microphone_test(String::new(), stopped, |_, _| {});
    h.pool
        .spawner()
        .spawn_local(async move { *slot.borrow_mut() = Some(test.await) })
        .unwrap();
    feed.unbounded_send(Ok(Some(vec![0.2; 1_600]))).unwrap();
    h.pool.run_until_stalled();
    stop.send(()).unwrap();
    h.pool.run_until_stalled();
    let result = done.borrow_mut().take().unwrap().unwrap();
    assert!(result.recording.unwrap().duration > 0.0);
    assert_eq!(audio.microphone_capture_stops(), 1);

    let _feed = audio.live_microphone();
    let (_stop, stopped) = oneshot::channel();
    let abandoned = voice.record_microphone_test(String::new(), stopped, |_, _| {});
    let mut abandoned = Box::pin(abandoned);
    h.run(futures::future::poll_fn(|cx| {
        let _ = abandoned.as_mut().poll(cx);
        std::task::Poll::Ready(())
    }));
    drop(abandoned);
    assert_eq!(
        audio.microphone_capture_stops(),
        2,
        "a dropped test releases it too"
    );
}

#[test]
fn playback_goes_to_this_device_only() {
    let mut h = Harness::new(OPERATE);
    let audio = h.server.host_platform().clone();
    let voice = h.runtime.voice_settings();
    h.run(voice.play_recording(vec![1, 2, 3])).unwrap();
    assert_eq!(audio.played_audio()[0].mime, "audio/wav");
    voice.stop_playback();
    h.pool.run_until_stalled();
    assert_eq!(audio.stopped_audio(), 1);
    audio.fail_audio_playback();
    assert!(h.run(voice.play_recording(vec![1])).is_err());
    assert!(
        h.server.all_http_calls().is_empty(),
        "no audio left the device"
    );
}

#[test]
fn refreshing_announces_a_changed_microphone_list_even_when_the_order_stays() {
    use futures::{FutureExt, StreamExt};
    let mut h = Harness::new(OPERATE);
    let audio = h.server.host_platform().clone();
    audio.set_microphones(true, microphones());
    audio.set_microphone_permission(Some(true));
    let voice = h.runtime.voice_settings();
    h.run(voice.refresh_microphones());
    h.pool.run_until_stalled();
    let order = voice.microphone_order();
    let mut changes = voice.changes();
    while changes.next().now_or_never().flatten().is_some() {}

    // The USB microphone is unplugged and the host missed it: Refresh finds out.
    audio.swap_microphones_quietly(vec![microphones()[0].clone()]);
    h.run(voice.refresh_microphones());
    assert_eq!(voice.microphone_order(), order, "the saved order stays");
    assert_eq!(voice.microphones().len(), 1);
    assert!(
        changes.next().now_or_never().flatten().is_some(),
        "the page hears that the list changed"
    );
}

fn fresh_runtime(h: &Harness) -> ClientRuntime<EnvironmentPlatform> {
    ClientRuntime::new(
        h.server.platform(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        Rc::new(|_| {}),
    )
}

/// A consent record that exists but cannot be read fails safe: the load reports the error,
/// audio is off rather than never chosen, and the web or mobile app's grants never apply.
#[test]
fn an_unreadable_consent_record_fails_safe_and_never_falls_back_to_imports() {
    let cloud =
        serde_json::to_value(fixed_cloud_destination(Harness::env(), Fixed::Openai)).unwrap();
    let mut h = Harness::unloaded(OPERATE);
    h.import(
        read_web_storage(
            "t3code:voice-audio-grant:v1",
            &serde_json::to_vec(&grant_json("web-cloud", cloud.clone())).unwrap(),
            false,
        )
        .unwrap(),
    );
    h.import(
        read_web_storage(
            "t3code:voice-cleanup-grant:v1",
            &serde_json::to_vec(&json!("web-clean")).unwrap(),
            false,
        )
        .unwrap(),
    );
    h.import(
        read_mobile_secure(
            "t3code.voice.audio-grant.v1",
            &serde_json::to_vec(&grant_json("mobile-cloud", cloud)).unwrap(),
        )
        .unwrap(),
    );
    h.import(read_mobile_document("voice-audio-grant-id", b"mobile-cloud").unwrap());
    let voice = h.runtime.voice_settings();
    h.run(voice.load_consent()).unwrap();
    h.run(voice.choose_audio_destination(None)).unwrap();
    h.run(voice.choose_transcript_cleanup(false)).unwrap();
    let audio = h.server.host_platform().clone();

    let again = fresh_runtime(&h);
    let reread = again.voice_settings();
    audio.fail_next_read("t3code:voice-audio-grant:v1");
    assert!(
        h.run(reread.load_consent()).is_err(),
        "the failure is surfaced"
    );
    assert!(reread.consent().hydrated);
    assert_eq!(reread.consent().audio, AudioChoice::Off);
    assert_eq!(reread.consent().cleanup, None);
    // A later choice still applies.
    h.run(reread.choose_audio_destination(Some(environment_destination(Harness::env()))))
        .unwrap();
    assert_eq!(
        grant_destination(&reread.consent().audio),
        Some(json!({"kind":"environment","environmentId":"env"}))
    );

    let again = fresh_runtime(&h);
    let reread = again.voice_settings();
    audio.fail_next_read("t3code:voice-cleanup-grant:v1");
    assert!(
        h.run(reread.load_consent()).is_err(),
        "the failure is surfaced"
    );
    assert!(reread.consent().hydrated);
    assert_eq!(
        reread.consent().cleanup,
        None,
        "never the imported cleanup grant"
    );
    assert_eq!(
        grant_destination(&reread.consent().audio),
        Some(json!({"kind":"environment","environmentId":"env"}))
    );
}

#[test]
fn an_unreadable_mobile_marker_fails_safe_without_reading_the_grant() {
    let cloud =
        serde_json::to_value(fixed_cloud_destination(Harness::env(), Fixed::Openai)).unwrap();
    let mut h = Harness::unloaded(OPERATE);
    h.import(
        read_mobile_secure(
            "t3code.voice.audio-grant.v1",
            &serde_json::to_vec(&grant_json("mobile-cloud", cloud)).unwrap(),
        )
        .unwrap(),
    );
    h.import(read_mobile_document("voice-audio-grant-id", b"mobile-cloud").unwrap());
    let platform = h.server.host_platform().clone();
    // Nothing was chosen here or on the web; the mobile app's marker cannot be read.
    platform.fail_next_read("mobile");
    let before = platform.secure_reads();
    let voice = h.runtime.voice_settings();
    assert!(h.run(voice.load_consent()).is_err());
    assert!(voice.consent().hydrated);
    assert_eq!(voice.consent().audio, AudioChoice::Off);
    assert_eq!(platform.secure_reads(), before, "the grant is never read");
}

/// `readLocalStorageValue` decodes an unreadable value to `null`: corrupt local bytes count as
/// never chosen here too, and since the local record exists, no import applies.
#[test]
fn corrupt_local_consent_counts_as_never_chosen_and_ignores_imports() {
    let cloud =
        serde_json::to_value(fixed_cloud_destination(Harness::env(), Fixed::Openai)).unwrap();
    let mut h = Harness::unloaded(OPERATE);
    h.import(
        read_web_storage(
            "t3code:voice-audio-grant:v1",
            &serde_json::to_vec(&grant_json("web-cloud", cloud)).unwrap(),
            false,
        )
        .unwrap(),
    );
    let write = StorageWrite {
        key: StorageKey::new("voice-consent", None, "t3code:voice-audio-grant:v1"),
        value: Some(b"{corrupt".to_vec()),
    };
    let platform = h.server.host_platform().clone();
    h.run(platform.write(StorageArea::Ordinary, vec![write]))
        .unwrap();
    let voice = h.runtime.voice_settings();
    h.run(voice.load_consent()).unwrap();
    assert_eq!(voice.consent().audio, AudioChoice::Unset);
}

/// `activeChoice` for a choice made on this device: the pending cloud choice applies only with
/// a `true` save marker, the previous one applies without a marker, and anything else is off.
#[test]
fn a_native_pending_choice_applies_only_with_a_true_save_marker() {
    let cloud =
        serde_json::to_value(fixed_cloud_destination(Harness::env(), Fixed::Openai)).unwrap();
    let marker_record = "t3code:voice-audio-grant:v1:saved:native-1";
    let record = |value: serde_json::Value| {
        serde_json::to_vec(&Record::new("voice-consent", None, marker_record, 1, value)).unwrap()
    };
    for (label, marker, expected) in [
        ("true", Some(record(json!(true))), Some("native-1")),
        ("missing", None, Some("local-0")),
        ("false", Some(record(json!(false))), None),
        ("string", Some(record(json!("true"))), None),
        ("corrupt", Some(b"{not json".to_vec()), None),
        (
            "wrong version",
            Some(
                serde_json::to_vec(&Record::new("voice-consent", None, marker_record, 2, true))
                    .unwrap(),
            ),
            None,
        ),
    ] {
        let mut h = Harness::unloaded(OPERATE);
        let platform = h.server.host_platform().clone();
        let choice = Record::new(
            "voice-consent",
            None,
            "t3code:voice-audio-grant:v1",
            1,
            json!({
                "pending": grant_json("native-1", cloud.clone()),
                "previous": grant_json("local-0", json!({"kind":"environment","environmentId":"env"})),
            }),
        );
        let mut writes = vec![StorageWrite {
            key: StorageKey::new("voice-consent", None, "t3code:voice-audio-grant:v1"),
            value: Some(serde_json::to_vec(&choice).unwrap()),
        }];
        if let Some(marker) = marker {
            writes.push(StorageWrite {
                key: StorageKey::new("voice-consent", None, marker_record),
                value: Some(marker),
            });
        }
        h.run(platform.write(StorageArea::Ordinary, writes))
            .unwrap();
        let voice = h.runtime.voice_settings();
        h.run(voice.load_consent()).unwrap();
        match expected {
            Some(id) => assert_eq!(voice.consent().grant().unwrap().id, id, "{label}"),
            None => assert_eq!(voice.consent().audio, AudioChoice::Off, "{label}"),
        }
    }
}

#[test]
fn a_test_cancelled_while_the_microphone_opens_never_opens_it() {
    let mut h = Harness::new(OPERATE);
    let audio = h.server.host_platform().clone();
    audio.set_microphones(true, microphones());
    audio.set_microphone_permission(Some(true));
    let gate = audio.hold_microphone_open();
    let voice = h.runtime.voice_settings();
    let (stop, stopped) = oneshot::channel::<()>();
    let done = Rc::new(RefCell::new(None));
    let slot = done.clone();
    let test = voice.record_microphone_test(String::new(), stopped, |_, _| {});
    h.pool
        .spawner()
        .spawn_local(async move { *slot.borrow_mut() = Some(test.await) })
        .unwrap();
    h.pool.run_until_stalled();
    // The row goes away while the host is still opening the microphone.
    drop(stop);
    h.pool.run_until_stalled();
    let result = done.borrow_mut().take().expect("the test ended").unwrap();
    assert!(result.recording.is_none() && result.error.is_none());
    let _ = gate.send(());
    h.pool.run_until_stalled();
    assert!(audio.opened_microphones().is_empty(), "never opened");
}

fn grant_json(id: &str, destination: serde_json::Value) -> serde_json::Value {
    json!({"id": id, "destination": destination})
}

#[test]
fn consent_imported_from_the_web_app_applies_until_a_choice_is_made_here() {
    let local = json!({"kind":"environment","environmentId":"env"});
    let cloud =
        serde_json::to_value(fixed_cloud_destination(Harness::env(), Fixed::Openai)).unwrap();
    let web = |key: &str, value: serde_json::Value| {
        read_web_storage(key, &serde_json::to_vec(&value).unwrap(), false).unwrap()
    };

    let mut h = Harness::unloaded(OPERATE);
    h.import(web(
        "t3code:voice-audio-grant:v1",
        grant_json("web-1", local.clone()),
    ));
    h.import(web("t3code:voice-cleanup-grant:v1", json!("clean-1")));
    let voice = h.runtime.voice_settings();
    h.run(voice.load_consent()).unwrap();
    assert_eq!(voice.consent().grant().unwrap().id, "web-1");
    assert_eq!(voice.consent().cleanup.as_deref(), Some("clean-1"));
    // A choice made here wins over the imported one from then on.
    h.run(voice.choose_audio_destination(None)).unwrap();
    let again = ClientRuntime::new(
        h.server.platform(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        Rc::new(|_| {}),
    );
    h.run(again.voice_settings().load_consent()).unwrap();
    assert_eq!(again.voice_settings().consent().audio, AudioChoice::Off);

    // `activeChoice`: a pending cloud choice applies with its `true` save marker, the previous
    // choice applies without one, and any other marker means off.
    for (marker, expected) in [
        (Some(json!(true)), Some("cloud-1")),
        (None, Some("web-0")),
        (Some(json!(false)), None),
    ] {
        let mut h = Harness::unloaded(OPERATE);
        h.import(web(
            "t3code:voice-audio-grant:v1",
            json!({
                "pending": grant_json("cloud-1", cloud.clone()),
                "previous": grant_json("web-0", local.clone())
            }),
        ));
        if let Some(marker) = marker {
            h.import(web("t3code:voice-audio-grant:v1:saved:cloud-1", marker));
        }
        let voice = h.runtime.voice_settings();
        h.run(voice.load_consent()).unwrap();
        match expected {
            Some(id) => assert_eq!(voice.consent().grant().unwrap().id, id),
            None => assert_eq!(voice.consent().audio, AudioChoice::Off),
        }
    }
}

#[test]
fn consent_imported_from_the_mobile_app_needs_both_of_its_records() {
    let local = json!({"kind":"environment","environmentId":"env"});
    for (marker, applies) in [("m-1", true), ("other", false)] {
        let mut h = Harness::unloaded(OPERATE);
        h.import(
            read_mobile_secure(
                "t3code.voice.audio-grant.v1",
                &serde_json::to_vec(&grant_json("m-1", local.clone())).unwrap(),
            )
            .unwrap(),
        );
        h.import(read_mobile_document("voice-audio-grant-id", marker.as_bytes()).unwrap());
        let voice = h.runtime.voice_settings();
        h.run(voice.load_consent()).unwrap();
        if applies {
            assert_eq!(voice.consent().grant().unwrap().id, "m-1");
        } else {
            // `readVoiceGrant`: clearing either store revokes the grant.
            assert_eq!(voice.consent().audio, AudioChoice::Unset);
        }
    }

    // A cleared (empty) marker names no grant, so the secure store is never read.
    let mut h = Harness::unloaded(OPERATE);
    h.import(
        read_mobile_secure(
            "t3code.voice.audio-grant.v1",
            &serde_json::to_vec(&grant_json("", local)).unwrap(),
        )
        .unwrap(),
    );
    h.import(read_mobile_document("voice-audio-grant-id", b"").unwrap());
    let platform = h.server.host_platform().clone();
    let before = platform.secure_reads();
    let voice = h.runtime.voice_settings();
    h.run(voice.load_consent()).unwrap();
    assert_eq!(voice.consent().audio, AudioChoice::Unset);
    assert_eq!(platform.secure_reads(), before, "no secure-store lookup");
}
