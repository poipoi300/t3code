#![allow(clippy::unwrap_used)]

use super::*;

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
    assert!(outcome.failed);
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

fn queued_toggle(reconnect: ReconnectWith) -> (SettingsUpdateOutcome, Vec<Value>) {
    use crate::{
        ClientStore,
        composition::{ClientRuntime, Spawner},
        connection::Phase,
        testing::environment::FakeEnvironment,
    };
    use futures::{executor::LocalPool, task::LocalSpawnExt};
    use std::cell::RefCell;
    use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

    const UPDATE: &str = "server.updateSettings";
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
    let id = pool.run_until(runtime.pair(server.pairing())).unwrap();
    pool.run_until_stalled();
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
    assert_eq!(
        first.toast.unwrap().title.english(),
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
