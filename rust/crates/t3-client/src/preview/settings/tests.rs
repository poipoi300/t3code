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
    let report = fixture.host.defer_reply(REPORT);
    let env = EnvironmentId("host".into());
    let mut save = fixture
        .client
        .browser_settings()
        .save(Some(&env), BrowserPreference::Profile("work".into()));
    assert!(
        fixture
            .pool
            .run_until(async { futures::poll!(&mut save) })
            .is_pending()
    );
    fixture.pool.run_until_stalled();
    assert_eq!(
        fixture.host.calls(REPORT).last().expect("save report")["defaultProfileId"],
        "work"
    );

    let platform = fixture.host.platform();
    let saved = fixture
        .pool
        .run_until(platform.get(StorageArea::Ordinary, fixture.key.clone()))
        .expect("stored bytes");
    let read = fixture.host.defer_read(fixture.key.clone());
    report.send(Ok(Value::Null)).expect("acknowledge report");
    fixture.pool.run_until_stalled();
    assert!(
        fixture
            .pool
            .run_until(async { futures::poll!(&mut save) })
            .is_pending(),
        "save is waiting for the storage read"
    );

    let _reconnect = fixture.host.defer_socket();
    fixture.host.disconnect_sockets();
    fixture.pool.run_until_stalled();
    assert_eq!(
        fixture.client.browser_settings().compatibility(&env),
        BrowserCompatibility::Disconnected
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
