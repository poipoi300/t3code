//! Project import on the real Welcome route against paired session RPCs.
use super::onb_1::{
    launch_import, launch_import_with_history, launch_import_with_one_scan,
    launch_import_with_pending_scan, launch_import_with_truncated_empty_scan,
};
use futures::FutureExt;
use nsh_testing::Headless;
use serde_json::json;
use t3_client::{
    platform::{Storage, StorageArea, StorageKey},
    testing::{
        CallKind,
        environment::{FakeEnvironment, shell},
    },
    types::EnvironmentId,
};

const SCAN: &str = "agentSessions.scan";
const IMPORT: &str = "agentSessions.import";
const CREATE: &str = "projects.mutate";
const LIMIT: &str = "Scan limit reached. Some projects or conversations may be missing.";
const KNOWN: &str = r"role:checkbox[/^\/workspace\/project$/]";
const LOST: &str = "Connection lost. The change may not have applied.";

pub(super) fn script_import(server: &FakeEnvironment, remote: bool, replies: usize) {
    for method in [SCAN, IMPORT] {
        server.register(method, CallKind::Unary);
    }
    if remote {
        server.register(CREATE, CallKind::Unary);
    }
    let mut candidates = vec![json!({
        "title":"Local repository","path":"/workspace/one",
        "sources":["codex"],"threadCount":3,"lastActiveAt":"2026-11-27T00:00:00.000Z",
        "alreadyImported":false,"git":{"remoteKey":"host/team/repo","repository":"team/repo"}
    })];
    if remote {
        candidates[0]["git"]["repository"] = json!("remote/repo");
    } else {
        let mut checkout = candidates[0].clone();
        checkout["path"] = json!("/workspace/two");
        checkout["threadCount"] = json!(4);
        checkout["sources"] = json!(["pi"]);
        candidates.push(checkout);
        candidates.push(json!({
            "title":"Existing project","path":"/workspace/project","projectId":"project",
            "sources":["claudeAgent"],"threadCount":2,"lastActiveAt":null,
            "alreadyImported":false,"git":null
        }));
    }
    for _ in 0..replies {
        server.reply(
            SCAN,
            Ok(json!({
                "scannedAt":"2026-12-01T00:00:00.000Z","truncated":!remote,"candidates":candidates
            })),
        );
    }
}

fn choose(app: &mut Headless, label: &str) {
    app.wait_for("role:combobox[Machine]")
        .expect("machine selector");
    app.press("role:combobox[Machine]").expect("open machines");
    let option = format!("role:option[{label}]");
    app.wait_for(&option).expect("machine option");
    app.press(&option).expect("select machine");
    app.wait_for(&format!("Setting up {label}."))
        .expect("switched machine");
}

fn review(app: &mut Headless) {
    app.wait_for("role:button[Review projects]")
        .expect("scan results");
    app.press("role:button[Review projects]").expect("review");
}

fn select_existing(app: &mut Headless) {
    review(app);
    app.wait_for("2 of 3 selected").expect("default selection");
    app.press("role:button[Select none]")
        .expect("clear defaults");
    app.press("role:button[Other folders]")
        .expect("expand other folders");
    app.press(KNOWN).expect("select the existing project");
    app.wait_for("role:button[Import threads and start]")
        .expect("continue");
}

#[test]
fn the_scan_limit_is_visible_on_the_machine_that_hit_it() {
    let (mut app, _) = launch_import();
    app.wait_for(LIMIT).expect("limit banner");
}

#[test]
fn the_scan_groups_checkouts_by_repository() {
    let (mut app, host) = launch_import();
    review(&mut app);
    app.wait_for("2 of 3 selected")
        .expect("recent new repositories selected");
    assert_eq!(app.screen().count("role:checkbox[team/repo]"), Ok(1));
    assert!(app.screen().shows("7 threads"));
    assert!(
        app.screen()
            .matches("role:checkbox[Other folders]")
            .expect("other folders")
    );
    let checkout = r"role:checkbox[/^\/workspace\/one$/]";
    app.wait_for(checkout).expect("repository starts expanded");
    app.press("role:button[team/repo]")
        .expect("collapse repository");
    assert!(!app.screen().matches(checkout).unwrap());
    app.press("role:checkbox[team/repo]")
        .expect("toggle both checkouts");
    app.wait_for("0 of 3 selected")
        .expect("toggled as one repository");
    assert_eq!(host.inspect(|p| p.server.calls(SCAN)), [json!({})]);
}

#[test]
fn the_machine_selector_switches_scans_and_restores_each_machines_saved_picks() {
    let (mut app, host) = launch_import();
    select_existing(&mut app);
    let saved = host.inspect(|p| {
        let key = StorageKey::new(
            "welcome-import-selection",
            Some(EnvironmentId("env".into())),
            "selection",
        );
        p.server
            .platform()
            .get(StorageArea::Ordinary, key)
            .now_or_never()
            .expect("immediate read")
            .expect("read")
            .expect("stored picks")
    });
    let saved: serde_json::Value = serde_json::from_slice(&saved).expect("selection JSON");
    assert_eq!(saved["keys"], json!(["[\"env\",\"/workspace/project\"]"]));
    choose(&mut app, "Other computer");
    review(&mut app);
    app.wait_for("remote/repo")
        .expect("the other machine's scan");
    app.wait_for("1 of 1 selected")
        .expect("independent defaults");
    assert!(!app.screen().shows(LIMIT));
    app.press("role:button[Select none]")
        .expect("save remote choice");
    choose(&mut app, "This computer");
    review(&mut app);
    app.wait_for("1 of 3 selected")
        .expect("restored local choice");
    app.wait_for("role:button[Import threads and start]")
        .expect("existing project selected");
    choose(&mut app, "Other computer");
    review(&mut app);
    app.wait_for("0 of 1 selected")
        .expect("restored remote choice");
    assert!(host.inspect(|p| !p.remote.as_ref().expect("remote").calls(SCAN).is_empty()));
}

#[test]
fn the_machine_selector_uses_the_other_computers_scan_and_capabilities() {
    let (mut app, host) = launch_import();
    choose(&mut app, "Other computer");
    review(&mut app);
    app.wait_for("remote/repo").expect("remote scan");
    app.wait_for("Start without an agent")
        .expect("remote agent readiness");
    assert!(host.inspect(|p| !p.remote.as_ref().expect("remote").calls(SCAN).is_empty()));
}

#[test]
fn the_machine_selector_replaces_the_welcome_hash_with_the_encoded_machine_id() {
    let (mut app, host) = launch_import_with_history();
    choose(&mut app, "Other computer");
    assert_eq!(
        host.inspect(|p| p
            .location
            .get()
            .expect("URL state")
            .location
            .with(|location| location.href())),
        "/welcome#agents:remote%25machine",
    );
}

#[test]
fn continue_imports_only_the_picked_project_with_its_expected_root() {
    let (mut app, host) = launch_import();
    select_existing(&mut app);
    host.inspect(|p| {
        p.server
            .reply(IMPORT, Ok(json!({"importedCount":2,"skippedCount":0})))
    });
    app.press("role:button[Import threads and start]")
        .expect("continue");
    app.wait_for("Imported 2 threads").expect("import finished");
    app.wait_for_gone("Welcome to T3 Code", std::time::Duration::from_secs(5))
        .expect("left setup");
    let (local, remote) = host.inspect(|p| {
        (
            p.server.calls(IMPORT),
            p.remote.as_ref().expect("remote").calls(IMPORT),
        )
    });
    assert_eq!(
        local,
        [json!({"projectId":"project","expectedWorkspaceRoot":"/workspace/project"})]
    );
    assert!(remote.is_empty());
}

#[test]
fn continue_from_another_computer_creates_and_imports_only_there() {
    let (mut app, host) = launch_import();
    choose(&mut app, "Other computer");
    app.wait_for("Import 1 project and its threads")
        .expect("remote project selected");
    host.inspect(|p| {
        let target = p.remote.as_ref().expect("remote");
        let mut created = shell(&[])["projects"][0].clone();
        created["deletedAt"] = json!(null);
        target.reply(CREATE, Ok(created));
        target.reply(IMPORT, Ok(json!({"importedCount":0,"skippedCount":1})));
    });
    app.press("role:button[Start without an agent]")
        .expect("continue on remote");
    app.wait_for("Some history was not imported")
        .expect("remote history attempted");
    assert!(app.screen().shows("1 thread could not be imported."));
    let (created, imported) = host.inspect(|p| {
        assert!(p.server.calls(IMPORT).is_empty());
        assert!(p.server.calls(CREATE).is_empty());
        let target = p.remote.as_ref().expect("remote");
        (target.calls(CREATE), target.calls(IMPORT))
    });
    assert_eq!(created.len(), 1);
    assert_eq!(created[0]["workspaceRoot"], "/workspace/one");
    assert_eq!(imported.len(), 1);
    assert_eq!(imported[0]["projectId"], created[0]["projectId"]);
}

#[test]
fn a_lost_import_reply_reports_the_uncertain_outcome_without_a_retry_action() {
    let (mut app, host) = launch_import();
    select_existing(&mut app);
    let _reply = host.inspect(|p| p.server.defer_reply(IMPORT));
    app.press("role:button[Import threads and start]")
        .expect("continue");
    app.wait_for("role:button[Importing…]")
        .expect("import pending");
    host.inspect(|p| {
        assert_eq!(p.server.calls(IMPORT).len(), 1);
        p.server.disconnect_sockets();
    });
    app.wait_for(LOST).expect("uncertain delivery notice");
    app.wait_for_gone("Welcome to T3 Code", std::time::Duration::from_secs(5))
        .expect("setup complete");
    assert!(
        !app.screen()
            .matches("role:button[Retry]")
            .expect("no import retry")
    );
    assert_eq!(host.inspect(|p| p.server.calls(IMPORT).len()), 1);
}

#[test]
fn a_project_selected_on_a_disconnected_session_is_refused_before_sending() {
    let (mut app, host) = launch_import();
    select_existing(&mut app);
    let pending = host.inspect(|p| {
        p.server.defer_read(StorageKey::new(
            "welcome-import-attempt",
            Some(EnvironmentId("env".into())),
            "/workspace/project",
        ))
    });
    app.press("role:button[Import threads and start]")
        .expect("continue");
    app.wait_for("role:button[Importing…]")
        .expect("bound before storage returns");
    host.inspect(|p| p.server.disconnect_sockets());
    app.settle();
    pending.send(None).expect("release the paused import");
    app.wait_for("Connection or selection changed. Review and try again.")
        .expect("session refusal");
    assert!(app.screen().shows("Welcome to T3 Code"));
    assert!(host.inspect(|p| p.server.calls(IMPORT).is_empty()));
}

#[test]
fn a_scan_limit_is_visible_even_when_it_found_no_projects() {
    let mut app = launch_import_with_truncated_empty_scan();
    app.wait_for(LIMIT)
        .expect("scan limit with zero candidates");
    assert!(
        !app.screen()
            .matches("role:button[Review projects]")
            .unwrap()
    );
}

fn saved_picks(environment: &str) -> StorageKey {
    StorageKey::new(
        "welcome-import-selection",
        Some(EnvironmentId(environment.into())),
        "selection",
    )
}

#[test]
fn start_waits_for_saved_picks_when_a_scan_is_already_visible() {
    let (mut app, host) = launch_import();
    app.wait_for("role:button[Review projects]")
        .expect("local scan");
    let read = host.inspect(|p| p.server.defer_read(saved_picks("remote%machine")));
    choose(&mut app, "Other computer");
    review(&mut app);
    app.wait_for("remote/repo").expect("remote scan arrived");
    let start = "role:button[Start without an agent]";
    assert_eq!(app.screen().enabled(start), Ok(false));
    read.send(None).expect("picks loaded");
    app.wait_for("1 of 1 selected").expect("default picks");
    assert_eq!(app.screen().enabled(start), Ok(true));
}

#[test]
fn starting_before_a_scan_arrives_preserves_saved_picks() {
    let (mut app, host) = launch_import_with_pending_scan();
    app.wait_for("Looking for projects in your Claude Code, Codex, and Pi history…")
        .expect("scan is still pending");
    let key = saved_picks("env");
    let picks = br#"{"knownKeys":[],"keys":[],"optedOut":true}"#.to_vec();
    host.inspect({
        let (key, picks) = (key.clone(), picks.clone());
        move |p| {
            p.server
                .platform()
                .write(
                    StorageArea::Ordinary,
                    vec![t3_client::platform::StorageWrite {
                        key,
                        value: Some(picks),
                    }],
                )
                .now_or_never()
                .expect("ready write")
                .expect("save choices");
        }
    });
    app.wait_for("role:button[Start]").expect("ready agent");
    app.press("role:button[Start]").expect("finish before scan");
    app.wait_for_gone("Welcome to T3 Code", std::time::Duration::from_secs(5))
        .expect("setup complete");
    assert_eq!(
        host.inspect(move |p| p
            .server
            .platform()
            .get(StorageArea::Ordinary, key)
            .now_or_never()
            .expect("ready read")
            .expect("read choices")),
        Some(picks)
    );
}

#[test]
fn other_folders_can_be_opened_and_closed_without_changing_picks() {
    let (mut app, _) = launch_import();
    review(&mut app);
    assert!(!app.screen().matches(KNOWN).unwrap());
    app.press("role:button[Other folders]")
        .expect("open folders");
    app.wait_for(KNOWN).expect("folder row");
    app.press(KNOWN).expect("pick folder");
    app.wait_for("3 of 3 selected").expect("folder selected");
    app.press("role:button[Other folders]")
        .expect("close folders");
    assert!(!app.screen().matches(KNOWN).unwrap());
    assert!(app.screen().shows("3 of 3 selected"));
}

#[test]
fn the_main_checkbox_is_mixed_for_a_custom_subset_only() {
    let (mut app, _) = launch_import();
    review(&mut app);
    let main = "role:checkbox[Import projects and their threads]";
    let mixed = |app: &mut Headless| {
        app.screen()
            .accessibility_state(main)
            .expect("main checkbox")
            .checked
            == Some(nsh_core::Checked::Mixed)
    };
    assert!(!mixed(&mut app), "default subset");
    app.press(r"role:checkbox[/^\/workspace\/one$/]")
        .expect("remove one default");
    app.wait_for("1 of 3 selected").expect("custom subset");
    assert!(mixed(&mut app), "custom subset");
    app.press("role:button[Select all]").expect("select all");
    app.wait_for("3 of 3 selected").expect("all candidates");
    assert!(!mixed(&mut app), "all");
}

#[test]
fn a_failed_rescan_keeps_the_last_choices_importable() {
    let (mut app, host) = launch_import_with_one_scan();
    select_existing(&mut app);
    host.inspect(|p| {
        p.server.reply(
            SCAN,
            Err(json!({
                "_tag":"AgentSessionScanError","operation":"read-settings","cause":"unavailable"
            })),
        );
        p.client
            .first_run()
            .project_scans(EnvironmentId("env".into()))
            .refresh();
        p.server
            .reply(IMPORT, Ok(json!({"importedCount":1,"skippedCount":0})));
    });
    app.wait_for("role:button[Retry]").expect("scan retry");
    assert!(
        app.screen()
            .texts()
            .iter()
            .any(|text| text.starts_with("Could not check projects again. ")
                && text.len() > "Could not check projects again. ".len())
    );
    app.press("role:button[Import threads and start]")
        .expect("use retained selection");
    app.wait_for("Imported 1 thread").expect("import finished");
    assert_eq!(host.inspect(|p| p.server.calls(IMPORT).len()), 1);
}

#[test]
fn reopening_welcome_imports_new_history_for_the_same_project() {
    let (mut app, host) = launch_import_with_history();
    for count in [2, 5] {
        if count == 5 {
            host.inspect(|p| {
                p.location
                    .get()
                    .expect("URL state")
                    .request(t3_ui::state::url::UrlRequest::Replace("/welcome".into()))
            });
        }
        select_existing(&mut app);
        host.inspect(move |p| {
            p.server.reply(
                IMPORT,
                Ok(json!({
                    "importedCount":count,"skippedCount":0
                })),
            )
        });
        app.press("role:button[Import threads and start]")
            .expect("continue");
        app.wait_for(&format!("Imported {count} threads"))
            .expect("new count");
        app.wait_for_gone("Welcome to T3 Code", std::time::Duration::from_secs(5))
            .expect("setup complete");
    }
    assert_eq!(host.inspect(|p| p.server.calls(IMPORT).len()), 2);
}

#[test]
fn agent_settings_cannot_navigate_away_during_import() {
    let (mut app, host) = launch_import();
    select_existing(&mut app);
    let reply =
        host.inspect(|p| {
            let id = EnvironmentId("env".into());
            let store = p.client.store();
            let snapshot = store.snapshot();
            let env = &snapshot.environments[&id];
            let mut config = env.config.as_deref().expect("config").clone();
            let mut broken = config.providers.0[0].clone();
            broken.instance_id.0 = "codex_old".into();
            broken.display_name = Some(Some(t3_contracts::base_schemas::TrimmedNonEmptyString(
                "Old Codex".into(),
            )));
            broken.compatibility_advisory = Some(serde_json::from_value(json!({
            "status":"broken", "message":null,"recommendedVersion":null,"recommendedRange":null
        })).expect("compatibility advisory"));
            config.settings.provider_instances.insert(
                broken.instance_id.clone(),
                serde_json::from_value(json!({"driver":"codex","enabled":true}))
                    .expect("enabled provider"),
            );
            config.providers.0.push(broken);
            assert!(store.set_config(&id, env.session, config));
            p.server.defer_reply(IMPORT)
        });
    let update = "role:button[Update: Old Codex]";
    app.wait_for(update).expect("settings button");
    assert_eq!(app.screen().enabled(update), Ok(true));
    app.press("role:button[Import threads and start]")
        .expect("start import");
    app.wait_for("role:button[Importing…]")
        .expect("import is pending");
    assert_eq!(app.screen().enabled(update), Ok(false));
    reply
        .send(Ok(json!({"importedCount":1,"skippedCount":0})))
        .expect("finish import");
    app.wait_for("Imported 1 thread")
        .expect("import stayed on Welcome");
}

#[test]
fn retrying_a_failed_setup_save_keeps_the_import_picks_locked() {
    let (mut app, host) = launch_import();
    select_existing(&mut app);
    let reply = host.inspect(|p| p.server.defer_reply(IMPORT));
    app.press("role:button[Import threads and start]")
        .expect("start import");
    app.wait_for("role:button[Importing…]")
        .expect("import pending");
    host.inspect(|p| {
        p.server
            .defer_read(StorageKey::new(
                "client-settings",
                None,
                "t3code:client-settings:v1",
            ))
            .send(Some(b"invalid settings record".to_vec()))
            .expect("reject the next settings read");
    });
    reply
        .send(Ok(json!({"importedCount":0,"skippedCount":1})))
        .expect("finish import");
    app.wait_for("Could not finish setup").expect("save failed");
    assert_eq!(app.screen().enabled(KNOWN), Ok(false));
    app.press("role:button[Finish setup]").expect("retry save");
    app.wait_for_gone("Welcome to T3 Code", std::time::Duration::from_secs(5))
        .expect("setup complete");
    assert_eq!(host.inspect(|p| p.server.calls(IMPORT).len()), 1);
}
