//! The browser import wizard on Settings → Browser, against a fake host that answers the import
//! actions and a fake local environment that receives the new profile.
use crate::support::DESKTOP;
use futures::FutureExt;
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::json;
use std::rc::Rc;
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    platform::{HostReply, PlatformError},
    preview::browser_import::BrowserImportHostReply,
    testing::{CallKind, environment::FakeEnvironment},
    types::EnvironmentId,
};
use t3_contracts::browser_import::BrowserImportResult;
use t3_ui::{
    runtime::{Rt, host::Choice},
    screens::settings::shell,
    state::nav::{Navigator, Route, SettingsPage},
    theme,
};

const REPORT: &str = "preview.reportProfiles";
const DISCOVERY: &str = "subscribeDiscoveredLocalServers";
const ADD: &str = "role:button[Add profile]";
const FIREFOX: &str = "role:menuitem[Firefox]";
const IMPORT: &str = "role:button[Import]";
const CHANGED: &str = "Connection or selection changed. Review and try again.";
const UNKNOWN: &str = "Connection lost. The change may not have applied.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    /// The host lists Firefox and imports three cookies.
    Imports,
    /// Firefox is running at first, then quits.
    Running,
    /// The managed policy forbids importing cookies.
    Denied,
    /// This host cannot read other browsers.
    NoHost,
    /// The session is lost while the host imports.
    LostDuringImport,
}

const CASES: [Case; 5] = [
    Case::Imports,
    Case::Running,
    Case::Denied,
    Case::NoHost,
    Case::LostDuringImport,
];

#[derive(Clone, PartialEq, Props)]
struct FixtureProps {
    case: usize,
}

fn firefox(running: bool) -> serde_json::Value {
    json!([
        {"id":"firefox","name":"Firefox","profiles":if running { json!([]) } else {
            json!([{"directory":"abc.default","name":"default","cookieCount":12}])
        },"unavailable":if running { json!("browserRunning") } else { json!(null) }},
        {"id":"chrome","name":"Chrome","profiles":[],"unavailable":"notInstalled"}
    ])
}

fn imported(count: i64) -> Result<HostReply, PlatformError> {
    Ok(HostReply::Document(
        serde_json::to_value(BrowserImportHostReply::Imported(BrowserImportResult {
            imported: count,
            skipped: 1,
            skipped_domains: vec!["tracker.example".into()],
        }))
        .expect("encode"),
    ))
}

#[component]
fn ImportFixture(props: FixtureProps) -> impl IntoElement {
    theme::install(&theme::ThemeChoice::default());
    let case = CASES[props.case];
    provide_context(Navigator::new(Route::Settings(SettingsPage::Browser)));
    let owner = Owner::current();
    let spawn_task: Spawner = Rc::new(move |future| {
        owner.run(|| {
            spawn(future);
        })
    });
    let environment = EnvironmentId("browser-host".into());
    let server = FakeEnvironment::new(&environment.0, spawn_task.clone());
    server.set_permissions(&["orchestration:read", "preview:operate"]);
    server.edit_config(|config| {
        config["environment"]["capabilities"]["serverBrowser"] = json!(true);
        if case == Case::Denied {
            config["managedPolicy"] = json!({
                "organization":"Acme","lockedSettings":[],"limits":{"browserCookieImport":false}
            });
        }
    });
    server.register(DISCOVERY, CallKind::Stream);
    server.stream_snapshot(
        DISCOVERY,
        vec![json!({"servers":[],"scannedAt":"2026-12-03T00:00:00Z"})],
    );
    server.register(REPORT, CallKind::Unary);
    for _ in 0..4 {
        server.reply(REPORT, Ok(json!(null)));
    }
    let mut platform = server.platform();
    platform.browser_import = case != Case::NoHost;
    let fake = platform.fake.clone();
    fake.push_import_reply(Ok(HostReply::Document(firefox(case == Case::Running))));
    if case == Case::Running {
        fake.push_import_reply(Ok(HostReply::Document(firefox(false))));
    }
    fake.push_import_reply(imported(3));
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        platform.clone(),
        store.clone(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        spawn_task.clone(),
    );
    {
        let client = client.clone();
        let environment = environment.clone();
        let pairing = client.pair(server.pairing());
        spawn_task(
            async move {
                pairing.await.expect("pair the local environment");
                client.supply_test_primary_route(&environment);
            }
            .boxed_local(),
        );
    }
    if case == Case::LostDuringImport {
        let client = client.clone();
        let environment = environment.clone();
        fake.on_import(move |_| {
            client
                .client(&environment)
                .and_then(|connection| connection.session())
                .expect("session")
                .invalidate();
        });
    }
    let inspection = signal(String::new());
    {
        let client = client.clone();
        let environment = environment.clone();
        // F2: the session changes after the user opened the wizard.
        on_key("f2", move |_| {
            client
                .client(&environment)
                .and_then(|connection| connection.session())
                .expect("session")
                .invalidate();
        });
    }
    {
        let fake = fake.clone();
        let client = client.clone();
        on_key("f9", move |_| {
            let names = client
                .composer_preferences()
                .snapshot()
                .browser_profiles
                .iter()
                .map(|profile| profile.name.clone())
                .collect::<Vec<_>>();
            let requests = fake.import_requests();
            inspection.set(format!(
                "Import requests {}; new {:?}; profiles {names:?}",
                requests.len(),
                requests
                    .iter()
                    .map(|request| request.new_profile)
                    .collect::<Vec<_>>(),
            ));
        });
    }
    provide_context(Rt::new(store, Rc::new(client.clone()), Choice::Client));
    let page = view()
        .flex_1()
        .child(text(move || inspection.get()))
        .child(untracked(|| {
            shell::screen_for(SettingsPage::Browser, &client)
        }));
    t3_ui::ui::toast::toast_provider(page, t3_ui::ui::toast::Position::TopRight)
}

fn start(case: Case) -> Headless {
    let index = CASES
        .iter()
        .position(|candidate| *candidate == case)
        .expect("case");
    Headless::start(EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        environment: nsh_core::platform::Environment {
            os: nsh_core::platform::Os::Linux,
            idiom: nsh_core::platform::Idiom::Desktop,
            ..Default::default()
        },
        ..EngineConfig::new(Root::new::<ImportFixture>(move || FixtureProps {
            case: index,
        }))
    })
    .expect("headless browser import")
}

fn open_wizard(app: &mut Headless) {
    app.wait_for("Server browser available")
        .expect("browser capability");
    app.press(ADD).expect("open Add profile");
    app.wait_for(FIREFOX).expect("Firefox is listed");
    assert!(
        !app.screen()
            .matches("role:menuitem[Chrome]")
            .expect("valid selector"),
        "a browser that is not installed is not offered"
    );
    app.press(FIREFOX).expect("choose Firefox");
}

fn inspect(app: &mut Headless, expected: &str) {
    app.press_key("f9").expect("inspect");
    app.wait_for(expected).expect(expected);
}

#[test]
fn nothing_is_imported_until_the_import_button_confirms_it() {
    let mut app = start(Case::Imports);
    open_wizard(&mut app);
    app.wait_for("Import from Firefox").expect("configure step");
    app.wait_for("Choose which cookies to import for Fake host.")
        .expect("the destination is the local environment");
    app.wait_for("12 cookies").expect("cookie count");
    inspect(&mut app, "Import requests 0; new []; profiles []");
    app.press(IMPORT).expect("confirm");
    app.wait_for("Imported 3 cookies").expect("done step");
    app.wait_for("Added to Firefox for Fake host. 1 cookie skipped.")
        .expect("summary");
    app.wait_for("tracker.example").expect("skipped domain");
    inspect(
        &mut app,
        r#"Import requests 1; new [true]; profiles ["Firefox"]"#,
    );
}

#[test]
fn a_running_browser_asks_to_quit_and_rechecks_before_configuring() {
    let mut app = start(Case::Running);
    open_wizard(&mut app);
    app.wait_for("Quit Firefox to import").expect("quit step");
    app.press("role:button[I’ve quit it]").expect("recheck");
    app.wait_for("Import from Firefox")
        .expect("configure after quitting");
    inspect(&mut app, "Import requests 0; new []; profiles []");
}

#[test]
fn a_changed_session_refuses_before_the_host_is_asked() {
    let mut app = start(Case::Imports);
    open_wizard(&mut app);
    app.wait_for(IMPORT).expect("configure step");
    app.press_key("f2").expect("change the session");
    app.press(IMPORT).expect("confirm");
    app.wait_for(CHANGED).expect("session refusal wording");
    assert!(
        !app.screen()
            .matches("role:button[Try again]")
            .expect("valid selector"),
        "a refusal is reviewed, not retried in place"
    );
    inspect(&mut app, "Import requests 0; new []; profiles []");
}

#[test]
fn a_session_lost_during_the_import_is_delivery_unknown_and_never_replayed() {
    let mut app = start(Case::LostDuringImport);
    open_wizard(&mut app);
    app.press(IMPORT).expect("confirm");
    app.wait_for(UNKNOWN).expect("delivery unknown wording");
    assert!(
        !app.screen()
            .matches("role:button[Try again]")
            .expect("valid selector")
    );
    inspect(&mut app, "Import requests 1; new [true]; profiles []");
}

#[test]
fn a_managed_policy_denial_replaces_the_browser_list() {
    let mut app = start(Case::Denied);
    app.wait_for("Server browser available")
        .expect("browser capability");
    app.press(ADD).expect("open Add profile");
    app.wait_for("Acme's policy does not allow importing browser cookies.")
        .expect("policy sentence");
    assert!(!app.screen().matches(FIREFOX).expect("valid selector"));
}

#[test]
fn a_host_that_cannot_read_browsers_offers_no_import() {
    let mut app = start(Case::NoHost);
    app.wait_for("Server browser available")
        .expect("browser capability");
    app.press(ADD).expect("open Add profile");
    app.wait_for("role:menuitem[Blank profile]")
        .expect("menu open");
    assert!(!app.screen().shows("Import from"));
    inspect(&mut app, "Import requests 0; new []; profiles []");
}

/// Return typed twice on the focused Import button, faster than the wizard re-renders, reaches
/// the button both times: only the synchronous in-flight guard keeps it to one import.
#[test]
fn a_second_press_before_the_wizard_moves_on_does_not_import_twice() {
    let mut app = start(Case::Imports);
    open_wizard(&mut app);
    app.wait_for("12 cookies").expect("cookie count");
    // The configure step's sixth stop is Import (the screen does not report the focus; the
    // finished import below proves the Returns pressed it).
    for _ in 0..6 {
        app.press_key("tab").expect("move the focus");
    }
    app.press_keys(&["Return", "Return"])
        .expect("press Import twice, typed ahead");
    app.wait_for("Imported 3 cookies").expect("done step");
    inspect(
        &mut app,
        r#"Import requests 1; new [true]; profiles ["Firefox"]"#,
    );
}
