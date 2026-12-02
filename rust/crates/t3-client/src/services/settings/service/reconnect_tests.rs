#![allow(clippy::unwrap_used)]

use super::*;
use crate::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    connection::Phase,
    testing::environment::{EnvironmentPlatform, FakeEnvironment},
};
use futures::{executor::LocalPool, task::LocalSpawnExt};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

const UPDATE: &str = "server.updateSettings";

fn patch(value: Value) -> SettingsPatch {
    value.as_object().unwrap().clone()
}

#[test]
fn queued_plain_toggle_saves_after_same_registration_reconnect() {
    let (outcome, writes) = queued_toggle(ReconnectWith::Writable);
    assert!(!outcome.failed, "{outcome:?}");
    assert_eq!(outcome.saved_environments, ["Fake host"]);
    assert!(outcome.toast.is_none());
    assert_eq!(
        writes,
        [
            json!({"autoResumeLimitedThreads": false}),
            json!({"autoResumeLimitedThreads": true}),
        ]
    );
}

#[test]
fn queued_plain_toggle_waits_for_replacement_config_and_uses_its_baseline() {
    let (outcome, writes) = queued_toggle(ReconnectWith::IgnoringPatch);
    assert_eq!(
        writes,
        [
            json!({"autoResumeLimitedThreads": false}),
            json!({"autoResumeLimitedThreads": true}),
        ]
    );
    assert!(outcome.failed);
    let toast = outcome.toast.unwrap();
    assert!(toast.error);
    assert!(
        toast.description[0]
            .english()
            .contains("does not support this setting")
    );
}

#[test]
fn queued_plain_toggle_refuses_repair_of_the_same_environment_id() {
    assert_queued_toggle_refused(ReconnectWith::Repaired);
}

#[test]
fn queued_plain_toggle_refuses_when_the_replacement_lacks_write_permission() {
    assert_queued_toggle_refused(ReconnectWith::ReadOnly);
}

#[test]
fn queued_plain_toggle_refuses_a_setting_locked_in_the_replacement_config() {
    assert_queued_toggle_refused(ReconnectWith::Locked);
}

fn assert_queued_toggle_refused(reconnect: ReconnectWith) {
    let (outcome, writes) = queued_toggle(reconnect);
    assert_eq!(writes, [json!({"autoResumeLimitedThreads": false})]);
    assert_session_changed(outcome);
}

fn assert_session_changed(outcome: SettingsUpdateOutcome) {
    assert!(outcome.failed);
    assert!(outcome.saved_environments.is_empty());
    let notice = outcome.toast.unwrap();
    assert!(!notice.error);
    assert_eq!(
        notice.title.english(),
        ClientError::SessionChanged.to_string()
    );
}

#[derive(Clone, Copy)]
enum ReconnectWith {
    Writable,
    IgnoringPatch,
    Repaired,
    ReadOnly,
    Locked,
}

fn settings_fixture() -> (
    LocalPool,
    FakeEnvironment,
    ClientRuntime<EnvironmentPlatform>,
    Spawner,
) {
    let mut pool = LocalPool::new();
    let spawner = pool.spawner();
    let spawn: Spawner = Rc::new(move |future| spawner.spawn_local(future).unwrap());
    let server = FakeEnvironment::new("env", spawn.clone());
    server.set_permissions(&["orchestration:read", "settings:write"]);
    server.edit_config(|config| config["settings"]["autoResumeLimitedThreads"] = json!(true));
    let runtime = ClientRuntime::new(
        server.platform(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        spawn.clone(),
    );
    pool.run_until(runtime.pair(server.pairing())).unwrap();
    pool.run_until_stalled();
    (pool, server, runtime, spawn)
}

#[test]
fn invalid_settings_replies_distinguish_bound_writes_from_update_and_clear() {
    let (mut pool, server, runtime, _) = settings_fixture();
    let settings = runtime.settings();
    let all = settings.scope_view(SettingsPage::Threads, &SettingsScopeSearch::default());
    let project = settings.scope_view(
        SettingsPage::Threads,
        &SettingsScopeSearch {
            project: Some(all.groups[0].project_key.clone()),
            ..Default::default()
        },
    );
    let update = patch(json!({"autoResumeLimitedThreads": false}));
    for (save, title) in [
        (settings.update(&all, update.clone()), "Setting not saved"),
        (
            settings.update_bound(&all, update),
            "Connection lost. The change may not have applied.",
        ),
        (
            settings.clear(&project, &["sidebarAutoSettleOnMerge"]),
            "Setting not saved",
        ),
    ] {
        server.reply(UPDATE, Ok(json!("invalid settings")));
        assert_eq!(pool.run_until(save).toast.unwrap().title.english(), title);
    }
    assert_eq!(server.calls(UPDATE).len(), 3);
}

#[test]
fn a_scoped_settings_write_queued_at_disconnect_reports_session_changed() {
    let (mut pool, server, runtime, _) = settings_fixture();
    let settings = runtime.settings();
    let view = settings.scope_view(SettingsPage::Threads, &SettingsScopeSearch::default());
    server.disconnect_sockets();
    let result =
        pool.run_until(settings.update(&view, patch(json!({"autoResumeLimitedThreads": false}))));
    assert!(server.calls(UPDATE).is_empty());
    assert_session_changed(result);
}

#[test]
fn a_scoped_settings_plan_that_can_no_longer_bind_reports_session_changed() {
    let (mut pool, server, runtime, _) = settings_fixture();
    let settings = runtime.settings();
    let view = settings.scope_view(SettingsPage::Threads, &SettingsScopeSearch::default());
    let plan = plan_scoped_settings_patch(
        &view.scope,
        &view.selected.environments,
        &patch(json!({"autoResumeLimitedThreads": false})),
        view.device_only,
    );
    assert_eq!(plan.server_writes.len(), 1);
    server.disconnect_sockets();
    pool.run_until_stalled();

    let outcome = pool.run_until(settings.run(plan));
    assert!(server.calls(UPDATE).is_empty());
    assert_session_changed(outcome);
}

#[test]
fn an_inactive_settings_endpoint_reports_session_changed_before_permission_checks() {
    let (mut pool, server, runtime, _) = settings_fixture();
    let session = runtime
        .client(&EnvironmentId("env".into()))
        .unwrap()
        .session()
        .unwrap();
    session.invalidate();
    let outcome = pool.run_until(SettingsService::<EnvironmentPlatform>::send_settings_patch(
        &session,
        &patch(json!({"autoResumeLimitedThreads": false})),
        false,
    ));
    assert!(matches!(outcome, Err(SettingsSaveError::SessionChanged)));
    assert!(server.calls(UPDATE).is_empty());
}

#[test]
fn queued_browser_access_write_refuses_the_replacement_session() {
    let (mut pool, server, runtime, spawn) = settings_fixture();
    let settings = runtime.settings();
    let view = settings.scope_view(SettingsPage::Browser, &SettingsScopeSearch::default());
    let _first_reply = server.defer_reply(UPDATE);
    let first = settings.update_bound(&view, patch(json!({"enableAgentBrowserAccess": false})));
    spawn(
        async move {
            let _ = first.await;
        }
        .boxed_local(),
    );
    pool.run_until_stalled();

    let queued = settings.update_bound(&view, patch(json!({"enableAgentBrowserAccess": true})));
    let (done, result) = futures::channel::oneshot::channel();
    spawn(
        async move {
            done.send(queued.await).unwrap();
        }
        .boxed_local(),
    );
    pool.run_until_stalled();
    assert_eq!(server.calls(UPDATE).len(), 1);

    pool.run_until(runtime.reconnect(&EnvironmentId("env".into())))
        .unwrap();
    pool.run_until_stalled();
    assert_session_changed(pool.run_until(result).unwrap());
    assert_eq!(server.calls(UPDATE).len(), 1);
}

fn queued_toggle(reconnect: ReconnectWith) -> (SettingsUpdateOutcome, Vec<Value>) {
    let (mut pool, server, runtime, spawn) = settings_fixture();
    let id = EnvironmentId("env".into());
    let original = runtime.client(&id).unwrap().serial();

    let settings = runtime.settings();
    let view = settings.scope_view(SettingsPage::Threads, &SettingsScopeSearch::default());
    let _first_reply = server.defer_reply(UPDATE);
    let first = settings.update(&view, patch(json!({"autoResumeLimitedThreads": false})));
    let (finish_first, first_outcome) = futures::channel::oneshot::channel();
    spawn(
        async move {
            finish_first.send(first.await).unwrap();
        }
        .boxed_local(),
    );
    pool.run_until_stalled();
    let queued = settings.update(&view, patch(json!({"autoResumeLimitedThreads": true})));
    let result = Rc::new(RefCell::new(None));
    let output = result.clone();
    spawn(
        async move {
            *output.borrow_mut() = Some(queued.await);
        }
        .boxed_local(),
    );
    pool.run_until_stalled();
    assert_eq!(server.calls(UPDATE).len(), 1);
    assert!(result.borrow().is_none());

    let mut replacement = Value::Null;
    server.edit_config(|config| {
        config["settings"]["autoResumeLimitedThreads"] = json!(false);
        if matches!(reconnect, ReconnectWith::Locked) {
            config["managedPolicy"] = json!({
                "organization": "Example Corp",
                "lockedSettings": ["autoResumeLimitedThreads"]
            });
        }
        replacement = config.clone();
    });
    let release = server.defer_reply("server.getConfig");
    let mut response = replacement["settings"].clone();
    // Only the replacement baseline exposes a dropped write. The original config was true.
    if !matches!(reconnect, ReconnectWith::IgnoringPatch) {
        response["autoResumeLimitedThreads"] = json!(true);
    }
    server.reply(UPDATE, Ok(response));

    if matches!(reconnect, ReconnectWith::ReadOnly) {
        server.set_permissions(&["orchestration:read"]);
    }
    if matches!(reconnect, ReconnectWith::Repaired) {
        assert_eq!(pool.run_until(runtime.pair(server.pairing())).unwrap(), id);
        assert_ne!(runtime.client(&id).unwrap().serial(), original);
    } else {
        pool.run_until(runtime.reconnect(&id)).unwrap();
        assert_eq!(runtime.client(&id).unwrap().serial(), original);
    }
    pool.run_until_stalled();
    assert_eq!(server.calls(UPDATE).len(), 1);
    if !matches!(reconnect, ReconnectWith::Repaired) {
        assert!(
            result.borrow().is_none(),
            "must wait for the replacement config"
        );
    }
    release.send(Ok(replacement)).unwrap();
    pool.run_until_stalled();

    let first = pool.run_until(first_outcome).unwrap();
    assert!(first.failed);
    assert!(first.saved_environments.is_empty());
    let first_toast = first.toast.unwrap();
    assert!(!first_toast.error, "a lost reply is a warning");
    assert_eq!(
        first_toast.title.english(),
        ClientError::DeliveryUnknown.to_string()
    );

    let client = runtime.client(&id).unwrap();
    assert_eq!(
        client.state().phase,
        Phase::Connected,
        "{:?}",
        client.state()
    );
    assert_eq!(
        client
            .session()
            .unwrap()
            .grants_scope(t3_contracts::auth::AuthEnvironmentScope::SettingsWrite),
        Some(!matches!(reconnect, ReconnectWith::ReadOnly)),
    );
    let outcome = result.borrow_mut().take().unwrap();
    let writes = server
        .calls(UPDATE)
        .into_iter()
        .map(|call| call["patch"].clone())
        .collect();
    (outcome, writes)
}

#[test]
fn settings_summary_names_failed_and_refused_environments_in_one_toast() {
    let outcome = summarize_writes(vec![
        (
            "Office".into(),
            Err(SettingsSaveError::Failed("Disk is full.".into())),
        ),
        ("Studio".into(), Err(SettingsSaveError::SessionChanged)),
        ("Laptop".into(), Ok(())),
    ]);
    assert!(outcome.failed);
    assert_eq!(outcome.saved_environments, ["Laptop"]);
    let toast = outcome.toast.expect("combined outcome");
    assert!(toast.error);
    assert_eq!(
        toast
            .description
            .iter()
            .map(SettingsText::english)
            .collect::<Vec<_>>(),
        [
            "Could not save on Office: Disk is full.",
            "Connection changed on Studio. Review and try again.",
            "Saved on Laptop.",
        ],
    );
}

#[test]
fn settings_summary_names_saved_and_refused_environments_without_an_error() {
    let outcome = summarize_writes(vec![
        ("Studio".into(), Err(SettingsSaveError::SessionChanged)),
        ("Laptop".into(), Ok(())),
    ]);
    assert!(outcome.failed);
    assert_eq!(outcome.saved_environments, ["Laptop"]);
    let toast = outcome.toast.expect("mixed outcome");
    assert!(!toast.error);
    assert_eq!(
        toast
            .description
            .iter()
            .map(SettingsText::english)
            .collect::<Vec<_>>(),
        [
            "Connection changed on Studio. Review and try again.",
            "Saved on Laptop.",
        ],
    );
}

#[test]
fn browser_access_error_mapping_does_not_change_other_settings_saves() {
    let unsupported = || RpcCallError::<Value>::NotSent(ClientError::Unsupported("fixture"));
    assert!(
        matches!(settings_call_error(unsupported(), false), SettingsSaveError::Failed(message) if message == MISSING_PERMISSION)
    );
    assert!(matches!(
        settings_call_error(unsupported(), true),
        SettingsSaveError::SessionChanged
    ));
    assert!(
        matches!(settings_call_error(RpcCallError::<Value>::InvalidResponse, false), SettingsSaveError::Failed(message) if message == SAVE_FAILED)
    );
    assert!(matches!(
        settings_call_error(RpcCallError::<Value>::InvalidResponse, true),
        SettingsSaveError::DeliveryUnknown
    ));
}
