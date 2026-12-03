use super::*;
use crate::{
    ClientStore,
    composition::Spawner,
    persistence::Record,
    platform::{Storage, StorageArea, StorageKey, StorageWrite},
    testing::{
        CallKind,
        environment::{EnvironmentPlatform, FakeEnvironment},
    },
    types::{ThreadId, ThreadKey},
};
use futures::{executor::LocalPool, task::LocalSpawnExt};
use serde_json::{Value, json};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

pub(super) const REPORT: &str = "preview.reportProfiles";
const OPEN: &str = "preview.open";
pub(super) const CLEAR: &str = "preview.clearProfile";
const URL: &str = "https://example.test/";

pub(super) struct Fixture {
    pub(super) pool: LocalPool,
    pub(super) client: ClientRuntime<EnvironmentPlatform>,
    pub(super) host: FakeEnvironment,
    pub(super) peer: FakeEnvironment,
    pub(super) key: StorageKey,
}

impl Fixture {
    pub(super) fn new(default: &str) -> Self {
        let mut pool = LocalPool::new();
        let spawner = pool.spawner();
        let spawn: Spawner = Rc::new(move |future| {
            spawner.spawn_local(future).expect("spawn fixture task");
        });
        let host = FakeEnvironment::new("host", spawn.clone());
        let peer = FakeEnvironment::at_origin("peer", "https://peer.test", spawn.clone());
        for server in [&host, &peer] {
            server.set_permissions(&["orchestration:read", "preview:operate"]);
            server.edit_config(|config| {
                config["environment"]["capabilities"]["serverBrowser"] = json!(true);
            });
            server.register(REPORT, CallKind::Unary);
            server.register(OPEN, CallKind::Unary);
            server.register(CLEAR, CallKind::Unary);
            server.reply(REPORT, Ok(Value::Null));
        }
        let platform = host.platform().with_environment(&peer);
        let key = StorageKey::new("client-settings", None, "t3code:client-settings:v1");
        let settings: ClientSettingsSchema = serde_json::from_value(json!({
            "browserLinkTarget": "app",
            "browserDefaultProfileId": default,
            "browserProfiles": [{"id": "work", "name":"Work", "kind":"persistent"}]
        }))
        .expect("settings");
        let record = Record::new(&key.namespace, None, &key.record, 1, settings);
        pool.run_until(platform.write(
            StorageArea::Ordinary,
            vec![StorageWrite {
                key: key.clone(),
                value: Some(serde_json::to_vec(&record).expect("encode settings")),
            }],
        ))
        .expect("seed settings");
        let client = ClientRuntime::new(
            platform,
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        pool.run_until(client.pair(host.pairing()))
            .expect("pair host");
        pool.run_until_stalled();
        Self {
            pool,
            client,
            host,
            peer,
            key,
        }
    }

    pub(super) fn stored_settings(&mut self) -> ClientSettingsSchema {
        let raw = self
            .pool
            .run_until(
                self.host
                    .platform()
                    .get(StorageArea::Ordinary, self.key.clone()),
            )
            .expect("read settings")
            .expect("stored settings");
        serde_json::from_slice::<Record<ClientSettingsSchema>>(&raw)
            .expect("decode settings")
            .payload
    }

    pub(super) fn set_host_browser_capability(&self, enabled: bool) {
        let environment = EnvironmentId("host".into());
        let store = self.client.store();
        let state = store.snapshot();
        let current = &state.environments[&environment];
        let mut config = (**current.config.as_ref().expect("connected config")).clone();
        config.environment.capabilities.server_browser = Some(enabled);
        assert!(store.set_config(&environment, current.session, config));
    }
}

#[test]
fn a_profile_report_that_never_left_reports_session_changed() {
    let mut fixture = Fixture::new("default");
    let session = fixture
        .client
        .client(&EnvironmentId("host".into()))
        .expect("host")
        .session()
        .expect("session");
    session.invalidate();
    let reports = fixture.host.calls(REPORT).len();
    let result = fixture.pool.run_until(report_profiles(
        &session,
        &ClientSettingsSchema::default(),
        Vec::new(),
        "default".into(),
    ));
    assert!(
        matches!(result, Err(ClientError::SessionChanged)),
        "{result:?}"
    );
    assert_eq!(fixture.host.calls(REPORT).len(), reports);
}

#[test]
fn profile_reports_follow_each_environment_and_the_device_default() {
    let mut fixture = Fixture::new("work");
    fixture
        .pool
        .run_until(fixture.client.pair(fixture.peer.pairing()))
        .expect("pair peer");
    fixture.pool.run_until_stalled();
    for server in [&fixture.host, &fixture.peer] {
        let reports = server.calls(REPORT);
        assert_eq!(reports.len(), 1, "report on connect");
        assert_eq!(reports[0]["defaultProfileId"], "work");
        assert_eq!(reports[0]["profiles"][0]["id"], "work");
        server.reply(REPORT, Ok(Value::Null));
    }

    fixture.host.reply(REPORT, Ok(Value::Null));
    let host = EnvironmentId("host".into());
    fixture
        .pool
        .run_until(fixture.client.browser_settings().save(
            Some(&host),
            BrowserPreference::Profile(DEFAULT_BROWSER_PROFILE_ID.into()),
        ))
        .expect("switch back to Default");
    fixture.pool.run_until_stalled();
    assert_eq!(
        fixture
            .peer
            .calls(REPORT)
            .iter()
            .map(|report| report["defaultProfileId"].clone())
            .collect::<Vec<_>>(),
        [json!("work"), json!("default")],
    );

    fixture.peer.reply(REPORT, Ok(Value::Null));
    fixture
        .pool
        .run_until(fixture.client.reconnect(&EnvironmentId("peer".into())))
        .expect("reconnect peer");
    fixture.pool.run_until_stalled();
    let reports = fixture.peer.calls(REPORT);
    assert_eq!(reports.len(), 3);
    assert_eq!(reports[2]["defaultProfileId"], "default");
}

fn assert_saved_profile(reply: Result<Value, Value>) {
    let mut fixture = Fixture::new("default");
    fixture.host.reply(REPORT, reply);
    fixture.host.reply(REPORT, Ok(Value::Null));
    let env = EnvironmentId("host".into());
    fixture
        .pool
        .run_until(
            fixture
                .client
                .browser_settings()
                .save(Some(&env), BrowserPreference::Profile("work".into())),
        )
        .expect("save the device profile");
    fixture.pool.run_until_stalled();
    let raw = fixture
        .pool
        .run_until(
            fixture
                .host
                .platform()
                .get(StorageArea::Ordinary, fixture.key),
        )
        .expect("read device settings")
        .expect("device settings");
    let record: Record<ClientSettingsSchema> =
        serde_json::from_slice(&raw).expect("decode settings");
    assert_eq!(record.payload.browser_default_profile_id, "work");
    let reports = fixture.host.calls(REPORT);
    assert_eq!(reports.len(), 2, "one on connect, one on save");
    assert_eq!(reports[1]["defaultProfileId"], "work");
}

#[test]
fn profile_selection_sends_one_report() {
    assert_saved_profile(Ok(Value::Null));
}

#[test]
fn profile_selection_persists_when_the_report_is_rejected() {
    assert_saved_profile(Err(json!({
        "_tag":"EnvironmentAuthorizationError", "message":"fixture rejection",
        "requiredScope":"preview:operate"
    })));
}

#[test]
fn profile_reporter_requires_capability_and_permission() {
    for (capability, scopes) in [
        (None, &["orchestration:read", "preview:operate"][..]),
        (Some(false), &["orchestration:read", "preview:operate"]),
        (Some(true), &["orchestration:read"]),
    ] {
        let mut fixture = Fixture::new("work");
        fixture.peer.edit_config(|config| {
            let capabilities = config["environment"]["capabilities"]
                .as_object_mut()
                .expect("fake server capabilities");
            if let Some(enabled) = capability {
                capabilities.insert("serverBrowser".into(), json!(enabled));
            } else {
                capabilities.remove("serverBrowser");
            }
        });
        fixture.peer.set_permissions(scopes);
        fixture
            .pool
            .run_until(fixture.client.pair(fixture.peer.pairing()))
            .expect("pair peer");
        fixture.pool.run_until_stalled();
        assert!(
            fixture.peer.calls(REPORT).is_empty(),
            "reported with serverBrowser={capability:?} and scopes {scopes:?}"
        );
    }
}

#[test]
fn profile_reporter_reports_a_new_generation_with_unchanged_config() {
    let mut fixture = Fixture::new("work");
    let env = EnvironmentId("host".into());
    let client = fixture.client.client(&env).expect("connected host");
    let store = client.store().clone();
    let before = store.snapshot().environments[&env].clone();
    // Poll a second reporter only at the two connected states, as a reporter
    // busy awaiting its last send may never observe the intermediate disconnect.
    let mut reporter = follow_profile_reports(client, fixture.client.composer_preferences());
    fixture.host.reply(REPORT, Ok(Value::Null));
    assert!(
        fixture
            .pool
            .run_until(async { futures::poll!(&mut reporter) })
            .is_pending()
    );
    fixture.pool.run_until_stalled();
    assert_eq!(fixture.host.calls(REPORT).len(), 2);

    fixture.host.reply(REPORT, Ok(Value::Null));
    fixture.host.reply(REPORT, Ok(Value::Null));
    fixture
        .pool
        .run_until(fixture.client.reconnect(&env))
        .expect("reconnect host");
    fixture.pool.run_until_stalled();
    let after = store.snapshot().environments[&env].clone();
    assert_ne!(before.session, after.session);
    assert!(Rc::ptr_eq(
        before.config.as_ref().expect("initial config"),
        after.config.as_ref().expect("retained config"),
    ));
    let reports_before = fixture.host.calls(REPORT).len();
    assert!(
        fixture
            .pool
            .run_until(async { futures::poll!(&mut reporter) })
            .is_pending()
    );
    fixture.pool.run_until_stalled();
    let reports = fixture.host.calls(REPORT);
    assert_eq!(reports.len(), reports_before + 1);
    assert_eq!(
        reports.last().expect("new session report")["defaultProfileId"],
        "work"
    );
}

#[test]
fn custom_profile_report_precedes_open_and_a_rejection_does_not_stop_it() {
    let mut fixture = Fixture::new("work");
    let report = fixture.host.defer_reply(REPORT);
    fixture.host.reply(OPEN, Ok(json!({
        "threadId":"thread", "tabId":"tab",
        "navStatus":{"_tag":"Success","url":URL,"title":"Page"},
        "canGoBack":false,"canGoForward":false,"runtime":"server","updatedAt":"2026-11-30T00:00:00Z"
    })));
    let preview = fixture.client.browser_preview(ThreadKey {
        environment: EnvironmentId("host".into()),
        thread: ThreadId("thread".into()),
    });
    let mut open = preview.open_link_in_app(URL.into()).expect("app link");
    assert!(
        fixture
            .pool
            .run_until(async { futures::poll!(&mut open) })
            .is_pending()
    );
    fixture.pool.run_until_stalled();
    let reports = fixture.host.calls(REPORT);
    assert_eq!(reports.len(), 2, "opening requests its own profile report");
    assert_eq!(reports[1]["defaultProfileId"], "work");
    assert!(fixture.host.calls(OPEN).is_empty(), "waits for the report");
    report
        .send(Err(json!({
            "_tag":"EnvironmentAuthorizationError", "message":"fixture rejection",
            "requiredScope":"preview:operate"
        })))
        .expect("reject report");
    fixture
        .pool
        .run_until(open)
        .expect("open despite the failed report");
    assert_eq!(fixture.host.calls(OPEN)[0]["profileId"], "work");
}

#[test]
fn profile_save_rechecks_the_session_after_the_storage_read() {
    let mut fixture = Fixture::new("default");
    let env = EnvironmentId("host".into());
    let service = fixture.client.browser_settings();
    let before = service.compatibility(&env);
    assert!(matches!(before, BrowserCompatibility::Available(_)));

    let platform = fixture.host.platform();
    let saved = fixture
        .pool
        .run_until(platform.get(StorageArea::Ordinary, fixture.key.clone()))
        .expect("stored bytes");
    let read = fixture.host.defer_read(fixture.key.clone());
    let mut save = service.save(Some(&env), BrowserPreference::Profile("work".into()));
    fixture.pool.run_until_stalled();
    assert!(
        fixture
            .pool
            .run_until(async { futures::poll!(&mut save) })
            .is_pending(),
        "save is waiting for the storage read"
    );

    fixture.host.reply(REPORT, Ok(Value::Null));
    fixture
        .pool
        .run_until(fixture.client.reconnect(&env))
        .expect("reconnect while the storage read is held");
    fixture.pool.run_until_stalled();
    let after = service.compatibility(&env);
    assert!(matches!(after, BrowserCompatibility::Available(_)));
    assert_ne!(
        before, after,
        "an equally capable session replaced the old one"
    );

    read.send(saved.clone()).expect("release the storage read");
    assert!(matches!(
        fixture.pool.run_until(save),
        Err(ClientError::SessionChanged)
    ));
    assert_eq!(
        fixture
            .pool
            .run_until(platform.get(StorageArea::Ordinary, fixture.key))
            .expect("read settings"),
        saved,
    );
}

#[test]
fn app_link_requires_the_server_browser_capability() {
    let fixture = Fixture::new("default");
    let environment = EnvironmentId("host".into());
    let store = fixture.client.store();
    let state = store.snapshot();
    let current = &state.environments[&environment];
    let mut config = (**current.config.as_ref().expect("connected config")).clone();
    config.environment.capabilities.server_browser = None;
    assert!(store.set_config(&environment, current.session, config));

    let preview = fixture.client.browser_preview(ThreadKey {
        environment,
        thread: ThreadId("thread".into()),
    });
    assert!(preview.open_link_in_app(URL.into()).is_none());
}

#[test]
fn profile_save_rechecks_compatibility_without_replacing_the_session() {
    let mut fixture = Fixture::new("default");
    let env = EnvironmentId("host".into());
    let service = fixture.client.browser_settings();
    let BrowserCompatibility::Available(generation) = service.compatibility(&env) else {
        panic!("browser must initially be available");
    };
    let platform = fixture.host.platform();
    let saved = fixture
        .pool
        .run_until(platform.get(StorageArea::Ordinary, fixture.key.clone()))
        .expect("stored bytes");
    let read = fixture.host.defer_read(fixture.key.clone());
    let save = service.save(Some(&env), BrowserPreference::Profile("work".into()));
    fixture.pool.run_until_stalled();

    fixture.set_host_browser_capability(false);
    assert_eq!(
        service.compatibility(&env),
        BrowserCompatibility::Unavailable(generation)
    );
    read.send(saved).expect("release transaction read");
    assert!(matches!(
        fixture.pool.run_until(save),
        Err(ClientError::SessionChanged)
    ));
    assert_eq!(
        fixture.stored_settings().browser_default_profile_id,
        "default"
    );
}

#[test]
fn a_profile_cannot_be_renamed_to_blank_or_renamed_through_a_built_in_id() {
    let mut fixture = Fixture::new("work");
    let service = fixture.client.browser_settings();
    for (id, name) in [
        ("work", "   "),
        ("default", "New"),
        ("incognito", "New"),
        ("missing", "New"),
    ] {
        let result = fixture.pool.run_until(service.save(
            None,
            BrowserPreference::RenameProfile {
                id: id.into(),
                name: name.into(),
            },
        ));
        assert!(result.is_err(), "rename {id:?} to {name:?}");
    }
    assert_eq!(fixture.stored_settings().browser_profiles[0].name, "Work");
    fixture
        .pool
        .run_until(service.save(
            None,
            BrowserPreference::RenameProfile {
                id: "work".into(),
                name: format!("  {}  ", "🧑".repeat(30)),
            },
        ))
        .expect("rename profile");
    let settings = fixture.stored_settings();
    assert_eq!(settings.browser_profiles[0].name, "🧑".repeat(24));
    assert_eq!(settings.browser_default_profile_id, "work");
}

#[test]
fn blank_profile_creation_uses_unique_names_and_enforces_the_limit_at_write_time() {
    let mut fixture = Fixture::new("work");
    let service = fixture.client.browser_settings();
    let preferences = fixture.client.composer_preferences();
    fixture
        .pool
        .run_until(preferences.update(|settings| {
            settings
                .browser_profiles
                .extend(
                    (1..BROWSER_PROFILE_MAX_COUNT - 1).map(|index| BrowserProfile {
                        id: format!("unused-{index}"),
                        name: if index == 1 {
                            "New profile".into()
                        } else {
                            format!("Existing {index}")
                        },
                        kind: BrowserProfileKind::Persistent,
                    }),
                );
        }))
        .expect("seed catalog one below the limit");
    let create = || {
        service.save(
            None,
            BrowserPreference::CreateProfile {
                name: "New profile".into(),
            },
        )
    };
    fixture
        .pool
        .run_until(create())
        .expect("create the last profile");
    let settings = fixture.stored_settings();
    assert_eq!(settings.browser_profiles.len(), BROWSER_PROFILE_MAX_COUNT);
    let created = settings.browser_profiles.last().expect("created profile");
    assert_eq!(created.name, "New profile 2");
    assert!(created.id.starts_with("profile-"));
    assert_eq!(created.kind, BrowserProfileKind::Persistent);
    assert!(fixture.pool.run_until(create()).is_err());
    assert_eq!(
        fixture.stored_settings().browser_profiles,
        settings.browser_profiles
    );
    assert_eq!(settings.browser_default_profile_id, "work");
}

#[test]
fn clear_keeps_the_profile_and_removing_the_current_default_resets_it() {
    let mut fixture = Fixture::new("work");
    fixture
        .pool
        .run_until(fixture.client.pair(fixture.peer.pairing()))
        .expect("pair peer");
    fixture.pool.run_until_stalled();
    let service = fixture.client.browser_settings();
    for (mode, profile) in [
        (ProfileDataOperation::Clear, "default"),
        (ProfileDataOperation::Clear, "work"),
        (ProfileDataOperation::Remove, "work"),
    ] {
        let command = service
            .bind_profile_data(mode, profile.into())
            .expect("bind destructive action");
        for server in [&fixture.host, &fixture.peer] {
            server.reply(CLEAR, Ok(Value::Null));
        }
        fixture
            .pool
            .run_until(service.run_profile_data(command))
            .expect("clear data");
        let settings = fixture.stored_settings();
        if mode == ProfileDataOperation::Clear {
            assert_eq!(settings.browser_default_profile_id, "work");
            assert_eq!(settings.browser_profiles[0].id, "work");
        } else {
            assert_eq!(settings.browser_default_profile_id, "default");
            assert!(settings.browser_profiles.is_empty());
        }
    }
    for server in [&fixture.host, &fixture.peer] {
        assert_eq!(
            server.calls(CLEAR),
            [
                json!({"profileId":"default"}),
                json!({"profileId":"work"}),
                json!({"profileId":"work"}),
            ]
        );
    }
    for (mode, id) in [
        (ProfileDataOperation::Remove, "default"),
        (ProfileDataOperation::Clear, "incognito"),
        (ProfileDataOperation::Remove, "work"),
    ] {
        assert!(matches!(
            service.bind_profile_data(mode, id.into()),
            Err(ClientError::SessionChanged)
        ));
    }
}

#[test]
fn clear_confirmation_refuses_a_replaced_session() {
    let mut fixture = Fixture::new("default");
    let service = fixture.client.browser_settings();
    let action = service
        .bind_profile_data(ProfileDataOperation::Clear, "work".into())
        .expect("bind clear");
    fixture.host.reply(REPORT, Ok(Value::Null));
    fixture
        .pool
        .run_until(fixture.client.reconnect(&EnvironmentId("host".into())))
        .expect("reconnect host");
    fixture.pool.run_until_stalled();
    assert!(matches!(
        fixture.pool.run_until(service.run_profile_data(action)),
        Err(ClientError::SessionChanged)
    ));
    assert!(fixture.host.calls(CLEAR).is_empty());
}

#[test]
fn clear_confirmation_refuses_a_changed_destination_set_before_sending() {
    let mut fixture = Fixture::new("default");
    let service = fixture.client.browser_settings();
    let action = service
        .bind_profile_data(ProfileDataOperation::Clear, "work".into())
        .expect("bind clear");
    fixture
        .pool
        .run_until(fixture.client.pair(fixture.peer.pairing()))
        .expect("pair peer");
    fixture.pool.run_until_stalled();
    assert!(matches!(
        fixture.pool.run_until(service.run_profile_data(action)),
        Err(ClientError::SessionChanged)
    ));
    assert!(fixture.host.calls(CLEAR).is_empty());
    assert!(fixture.peer.calls(CLEAR).is_empty());
}

#[test]
fn clear_confirmation_refuses_a_restricted_destination_before_sending_to_any() {
    let mut fixture = Fixture::new("default");
    fixture.peer.set_permissions(&["orchestration:read"]);
    fixture
        .pool
        .run_until(fixture.client.pair(fixture.peer.pairing()))
        .expect("pair restricted peer");
    fixture.pool.run_until_stalled();
    let service = fixture.client.browser_settings();
    assert!(!service.can_clear_profiles());
    let action = service
        .bind_profile_data(ProfileDataOperation::Clear, "work".into())
        .expect("bind sessions");
    assert!(matches!(
        fixture.pool.run_until(service.run_profile_data(action)),
        Err(ClientError::SessionChanged)
    ));
    assert!(fixture.host.calls(CLEAR).is_empty());
    assert!(fixture.peer.calls(CLEAR).is_empty());
}

#[test]
fn removing_a_profile_keeps_the_catalog_when_clear_does_not_finish() {
    for loses_reply in [false, true] {
        let mut fixture = Fixture::new("work");
        let service = fixture.client.browser_settings();
        let action = service
            .bind_profile_data(ProfileDataOperation::Remove, "work".into())
            .expect("bind removal");
        let held = fixture.host.defer_reply(CLEAR);
        let remove = service.run_profile_data(action);
        fixture.pool.run_until_stalled();
        assert_eq!(fixture.host.calls(CLEAR), [json!({"profileId":"work"})]);
        assert_eq!(fixture.stored_settings().browser_profiles[0].id, "work");
        if loses_reply {
            let _reconnect = fixture.host.defer_socket();
            fixture.host.disconnect_sockets();
            assert!(matches!(
                fixture.pool.run_until(remove),
                Err(ClientError::DeliveryUnknown)
            ));
            drop(held);
        } else {
            held.send(Err(json!({
                "_tag":"EnvironmentAuthorizationError", "message":"fixture rejection", "requiredScope":"preview:operate"
            }))).expect("reject clear");
            assert!(matches!(
                fixture.pool.run_until(remove),
                Err(ClientError::Rejected { .. })
            ));
        }
        let settings = fixture.stored_settings();
        assert_eq!(settings.browser_profiles[0].id, "work");
        assert_eq!(settings.browser_default_profile_id, "work");
    }
}

#[test]
fn clear_classifies_unsent_and_unconfirmed_calls() {
    for error in [
        RpcCallError::<Value>::NotSent(ClientError::Disconnected),
        RpcCallError::NotSent(ClientError::PermissionDenied {
            method: CLEAR.into(),
        }),
    ] {
        assert!(matches!(
            profile_write_error(error),
            ClientError::SessionChanged
        ));
    }
    for error in [
        RpcCallError::<Value>::Unknown,
        RpcCallError::Interrupted,
        RpcCallError::InvalidResponse,
        RpcCallError::Defect,
        RpcCallError::Overflow,
    ] {
        assert!(matches!(
            profile_write_error(error),
            ClientError::DeliveryUnknown
        ));
    }
}

#[test]
fn no_profile_data_action_can_bind_without_an_eligible_server() {
    let fixture = Fixture::new("default");
    fixture.set_host_browser_capability(false);
    let service = fixture.client.browser_settings();
    assert!(!service.can_clear_profiles());
    assert!(matches!(
        service.bind_profile_data(ProfileDataOperation::Clear, "default".into()),
        Err(ClientError::SessionChanged)
    ));
}

#[test]
fn stale_profile_confirmation_refuses_a_removed_catalog_entry() {
    let mut fixture = Fixture::new("work");
    let service = fixture.client.browser_settings();
    let action = service
        .bind_profile_data(ProfileDataOperation::Clear, "work".into())
        .expect("bind clear");
    fixture
        .pool
        .run_until(fixture.client.composer_preferences().update(|settings| {
            settings.browser_profiles.clear();
        }))
        .expect("remove profile in another view");
    assert!(matches!(
        fixture.pool.run_until(service.run_profile_data(action)),
        Err(ClientError::SessionChanged)
    ));
    assert!(fixture.host.calls(CLEAR).is_empty());
}

#[test]
fn removal_retains_settings_if_the_session_changes_after_the_clear_reply() {
    let mut fixture = Fixture::new("work");
    let service = fixture.client.browser_settings();
    let action = service
        .bind_profile_data(ProfileDataOperation::Remove, "work".into())
        .expect("bind remove");
    let held = fixture.host.defer_reply(CLEAR);
    let removal = service.run_profile_data(action);
    fixture.pool.run_until_stalled();
    assert_eq!(fixture.host.calls(CLEAR).len(), 1);
    let platform = fixture.host.platform();
    let saved = fixture
        .pool
        .run_until(platform.get(StorageArea::Ordinary, fixture.key.clone()))
        .expect("stored bytes");
    let read = fixture.host.defer_read(fixture.key.clone());
    held.send(Ok(Value::Null)).expect("clear finished");
    fixture.pool.run_until_stalled();

    fixture.host.reply(REPORT, Ok(Value::Null));
    fixture
        .pool
        .run_until(fixture.client.reconnect(&EnvironmentId("host".into())))
        .expect("replace session");
    fixture.pool.run_until_stalled();
    read.send(saved).expect("release settings transaction read");
    assert!(matches!(
        fixture.pool.run_until(removal),
        Err(ClientError::DeliveryUnknown)
    ));
    let settings = fixture.stored_settings();
    assert_eq!(settings.browser_profiles[0].id, "work");
    assert_eq!(settings.browser_default_profile_id, "work");
}

#[test]
fn clearing_one_of_multiple_servers_never_removes_the_profile() {
    let mut fixture = Fixture::new("work");
    fixture
        .pool
        .run_until(fixture.client.pair(fixture.peer.pairing()))
        .expect("pair peer");
    fixture.pool.run_until_stalled();
    let service = fixture.client.browser_settings();
    fixture.host.reply(CLEAR, Ok(Value::Null));
    fixture.peer.reply(CLEAR, Err(json!({
        "_tag":"EnvironmentAuthorizationError", "message":"denied", "requiredScope":"preview:operate"
    })));
    let action = service
        .bind_profile_data(ProfileDataOperation::Remove, "work".into())
        .expect("bind remove");
    assert!(matches!(
        fixture.pool.run_until(service.run_profile_data(action)),
        Err(ClientError::Rejected { .. })
    ));
    assert_eq!(fixture.host.calls(CLEAR).len(), 1);
    assert_eq!(fixture.peer.calls(CLEAR).len(), 1);
    assert_eq!(fixture.stored_settings().browser_profiles[0].id, "work");
}

#[test]
fn profile_data_distinguishes_offline_known_hosts_from_restricted_hosts() {
    let mut fixture = Fixture::new("work");
    fixture.peer.set_label("Peer studio");
    let peer = fixture
        .pool
        .run_until(fixture.client.pair(fixture.peer.pairing()))
        .expect("pair peer");
    fixture.pool.run_until_stalled();
    let service = fixture.client.browser_settings();
    assert_eq!(service.profile_data_availability(), Ok(()));

    fixture.peer.disconnect_sockets();
    fixture.pool.run_until_stalled();
    assert!(
        fixture.client.store().snapshot().environments[&peer]
            .config
            .is_some()
    );
    assert_eq!(
        service.profile_data_availability(),
        Err(ProfileDataUnavailable::Offline("Peer studio".into()))
    );

    fixture.peer.set_permissions(&["orchestration:read"]);
    fixture
        .pool
        .run_until(fixture.client.reconnect(&peer))
        .expect("reconnect peer");
    fixture.pool.run_until_stalled();
    assert_eq!(
        service.profile_data_availability(),
        Err(ProfileDataUnavailable::Restricted("Peer studio".into()))
    );
    assert!(fixture.peer.calls(CLEAR).is_empty());
}

#[test]
fn disabled_registrations_are_not_profile_data_destinations() {
    let mut fixture = Fixture::new("work");
    fixture
        .pool
        .run_until(fixture.client.pair(fixture.peer.pairing()))
        .expect("pair peer");
    let peer = EnvironmentId("peer".into());
    fixture
        .pool
        .run_until(fixture.client.set_saved_environment_enabled(&peer, false))
        .expect("disable peer");
    fixture.pool.run_until_stalled();
    assert!(
        fixture.client.store().snapshot().environments[&peer]
            .config
            .is_some()
    );
    let service = fixture.client.browser_settings();
    assert!(service.can_clear_profiles());
    for operation in [ProfileDataOperation::Clear, ProfileDataOperation::Remove] {
        fixture.host.reply(CLEAR, Ok(Value::Null));
        let action = service
            .bind_profile_data(operation, "work".into())
            .expect("bind only enabled host");
        fixture
            .pool
            .run_until(service.run_profile_data(action))
            .expect("operate on enabled host");
    }
    assert_eq!(fixture.host.calls(CLEAR).len(), 2);
    assert!(fixture.peer.calls(CLEAR).is_empty());
    assert!(fixture.stored_settings().browser_profiles.is_empty());
}

#[test]
fn restored_enabled_host_without_config_blocks_profile_removal() {
    let mut fixture = Fixture::new("work");
    fixture.peer.set_label("Offline studio");
    fixture
        .pool
        .run_until(fixture.client.pair(fixture.peer.pairing()))
        .expect("pair peer");
    fixture.pool.run_until_stalled();
    let _held = fixture.peer.defer_socket();
    let spawner = fixture.pool.spawner();
    let restarted = ClientRuntime::new(
        fixture.host.platform().with_environment(&fixture.peer),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        Rc::new(move |future| spawner.spawn_local(future).expect("spawn")),
    );
    fixture
        .pool
        .run_until(restarted.restore())
        .expect("restore");
    fixture.pool.run_until_stalled();
    let peer = EnvironmentId("peer".into());
    let entries = restarted.environments();
    assert!(
        entries
            .iter()
            .any(|entry| entry.id == peer && entry.state.desired)
    );
    assert!(
        restarted
            .store()
            .snapshot()
            .environments
            .get(&peer)
            .is_none_or(|state| state.config.is_none())
    );
    let service = restarted.browser_settings();
    assert_eq!(
        service.profile_data_availability(),
        Err(ProfileDataUnavailable::Offline("Offline studio".into()))
    );
    assert!(!service.can_clear_profiles());
    assert!(matches!(
        service.bind_profile_data(ProfileDataOperation::Remove, "work".into()),
        Err(ClientError::SessionChanged)
    ));
    assert!(fixture.host.calls(CLEAR).is_empty());
    assert_eq!(fixture.stored_settings().browser_profiles[0].id, "work");
}

#[test]
fn a_lost_clear_reply_takes_precedence_over_an_earlier_refusal() {
    let mut fixture = Fixture::new("work");
    fixture
        .pool
        .run_until(fixture.client.pair(fixture.peer.pairing()))
        .expect("pair peer");
    fixture.pool.run_until_stalled();
    fixture.host.reply(CLEAR, Err(json!({
        "_tag":"EnvironmentAuthorizationError", "message":"denied", "requiredScope":"preview:operate"
    })));
    let _held = fixture.peer.defer_reply(CLEAR);
    let service = fixture.client.browser_settings();
    let action = service
        .bind_profile_data(ProfileDataOperation::Remove, "work".into())
        .expect("bind");
    let save = service.run_profile_data(action);
    fixture.pool.run_until_stalled();
    assert_eq!(fixture.peer.calls(CLEAR).len(), 1);
    let _reconnect = fixture.peer.defer_socket();
    fixture.peer.disconnect_sockets();
    assert!(matches!(
        fixture.pool.run_until(save),
        Err(ClientError::DeliveryUnknown)
    ));
    assert_eq!(fixture.stored_settings().browser_profiles[0].id, "work");
}

#[test]
fn setting_default_refuses_a_removed_profile() {
    let mut fixture = Fixture::new("default");
    let service = fixture.client.browser_settings();
    let preferences = fixture.client.composer_preferences();
    fixture
        .pool
        .run_until(preferences.update(|settings| settings.browser_profiles.clear()))
        .expect("remove profile in another view");
    assert!(matches!(
        fixture
            .pool
            .run_until(service.save(None, BrowserPreference::Profile("work".into()))),
        Err(ClientError::SessionChanged)
    ));
    assert_eq!(
        fixture.stored_settings().browser_default_profile_id,
        "default"
    );
}

#[test]
fn removal_rechecks_the_catalog_after_the_clear_reply() {
    let mut fixture = Fixture::new("work");
    let service = fixture.client.browser_settings();
    let action = service
        .bind_profile_data(ProfileDataOperation::Remove, "work".into())
        .expect("bind");
    let held = fixture.host.defer_reply(CLEAR);
    let save = service.run_profile_data(action);
    fixture.pool.run_until_stalled();
    let preferences = fixture.client.composer_preferences();
    fixture
        .pool
        .run_until(preferences.update(|settings| settings.browser_profiles.clear()))
        .expect("remove profile in another view");
    held.send(Ok(Value::Null)).expect("release clear");
    assert!(matches!(
        fixture.pool.run_until(save),
        Err(ClientError::DeliveryUnknown)
    ));
    assert_eq!(fixture.stored_settings().browser_default_profile_id, "work");
}

#[test]
fn concurrent_device_edits_both_persist_when_storage_yields() {
    let mut fixture = Fixture::new("default");
    let platform = fixture.host.platform();
    let prior = fixture
        .pool
        .run_until(platform.get(StorageArea::Ordinary, fixture.key.clone()))
        .expect("read fixture settings");
    let held = fixture.host.defer_read(fixture.key.clone());
    let preferences = fixture.client.composer_preferences();
    let mut rename = Box::pin(preferences.update(|settings| {
        settings.browser_profiles[0].name = "Research".into();
    }));
    fixture
        .pool
        .run_until(async { assert!(futures::poll!(&mut rename).is_pending()) });
    let mut floating = Box::pin(preferences.update(|settings| {
        settings.browser_auto_show_floating_preview = false;
    }));
    let floating_now = fixture
        .pool
        .run_until(async { futures::poll!(&mut floating) });
    held.send(prior).expect("release the first storage read");
    fixture.pool.run_until(rename).expect("save rename");
    match floating_now {
        std::task::Poll::Ready(result) => result,
        std::task::Poll::Pending => fixture.pool.run_until(floating),
    }
    .expect("save floating preference");
    let settings = fixture.stored_settings();
    assert_eq!(settings.browser_profiles[0].name, "Research");
    assert!(!settings.browser_auto_show_floating_preview);
}

#[test]
fn browser_and_scoped_settings_saves_keep_their_place_among_direct_writes() {
    for browser in [true, false] {
        let mut fixture = Fixture::new("default");
        let prefs = fixture.client.composer_preferences();
        let release = fixture.host.platform().fake.defer_transaction();
        let mut holder = Box::pin(prefs.update(|_| {}));
        assert!(holder.as_mut().now_or_never().is_none());
        let mut earlier = if browser {
            fixture
                .client
                .browser_settings()
                .save(None, BrowserPreference::AutoShowFloatingPreview(false))
        } else {
            fixture.client.settings().update_client(
                [("browserAutoShowFloatingPreview".into(), json!(false))]
                    .into_iter()
                    .collect(),
            )
        };
        assert!(earlier.as_mut().now_or_never().is_none());
        fixture.pool.run_until_stalled();
        let mut latest =
            Box::pin(prefs.update(|settings| settings.browser_auto_show_floating_preview = true));
        assert!(latest.as_mut().now_or_never().is_none());
        release.send(()).expect("release holder");
        fixture.pool.run_until(holder).expect("save holder");
        let (earlier, latest) = fixture
            .pool
            .run_until(async { futures::join!(earlier, latest) });
        earlier.expect("save from settings");
        latest.expect("save direct edit");
        assert!(fixture.stored_settings().browser_auto_show_floating_preview);
    }
}

#[test]
fn ordinary_browser_and_scoped_saves_merge_the_current_storage_record() {
    for save in ["ordinary", "browser", "scoped"] {
        let mut fixture = Fixture::new("default");
        let prefs = fixture.client.composer_preferences();
        fixture
            .pool
            .run_until(prefs.load())
            .expect("load preferences");
        let other_window = crate::thread_views::composer::preferences::ComposerPreferences::new(
            Rc::new(fixture.host.platform()),
        );
        fixture
            .pool
            .run_until(other_window.update(|settings| {
                settings.browser_profiles[0].name = "Research".into();
            }))
            .expect("save from another window");
        assert_eq!(prefs.snapshot().browser_profiles[0].name, "Work");

        match save {
            "browser" => fixture.pool.run_until(
                fixture
                    .client
                    .browser_settings()
                    .save(None, BrowserPreference::AutoShowFloatingPreview(false)),
            ),
            "scoped" => fixture.pool.run_until(
                fixture.client.settings().update_client(
                    [("browserAutoShowFloatingPreview".into(), json!(false))]
                        .into_iter()
                        .collect(),
                ),
            ),
            _ => fixture.pool.run_until(prefs.update(|settings| {
                settings.browser_auto_show_floating_preview = false;
            })),
        }
        .expect("save setting");
        let stored = fixture.stored_settings();
        assert_eq!(stored.browser_profiles[0].name, "Research", "{save}");
        assert!(!stored.browser_auto_show_floating_preview, "{save}");
        assert_eq!(*prefs.snapshot(), stored, "{save}");
    }
}

#[test]
fn a_yielding_reload_does_not_publish_a_snapshot_older_than_a_save() {
    let mut fixture = Fixture::new("default");
    let platform = fixture.host.platform();
    let prior = fixture
        .pool
        .run_until(platform.get(StorageArea::Ordinary, fixture.key.clone()))
        .expect("read fixture settings");
    let held = fixture.host.defer_read(fixture.key.clone());
    let preferences = fixture.client.composer_preferences();
    let mut reload = Box::pin(preferences.load());
    fixture
        .pool
        .run_until(async { assert!(futures::poll!(&mut reload).is_pending()) });
    let mut save = Box::pin(
        preferences.update(|settings| settings.browser_auto_show_floating_preview = false),
    );
    let save_now = fixture.pool.run_until(async { futures::poll!(&mut save) });
    held.send(prior).expect("release the settings reload");
    fixture.pool.run_until(reload).expect("reload settings");
    match save_now {
        std::task::Poll::Ready(result) => result,
        std::task::Poll::Pending => fixture.pool.run_until(save),
    }
    .expect("save settings");
    assert!(!preferences.snapshot().browser_auto_show_floating_preview);
    assert!(!fixture.stored_settings().browser_auto_show_floating_preview);
}
