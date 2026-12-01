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

const REPORT: &str = "preview.reportProfiles";
const OPEN: &str = "preview.open";
const URL: &str = "https://example.test/";

struct Fixture {
    pool: LocalPool,
    client: ClientRuntime<EnvironmentPlatform>,
    host: FakeEnvironment,
    peer: FakeEnvironment,
    key: StorageKey,
}

impl Fixture {
    fn new(default: &str) -> Self {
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
    let load = fixture.host.defer_read(fixture.key.clone());
    let mut save = service.save(Some(&env), BrowserPreference::Profile("work".into()));
    fixture.pool.run_until_stalled();
    let read = fixture.host.defer_read(fixture.key.clone());
    load.send(saved.clone()).expect("release the settings load");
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
