//! Project import on the real Welcome route against paired session RPCs.
use super::onb_1::{launch_import, launch_import_with_history};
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

pub(super) fn script_import(server: &FakeEnvironment, remote: bool) {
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
    for _ in 0..4 {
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
    app.wait_for("Some thread history could not be imported.")
        .expect("remote history attempted");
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
