//! S11/O06: the desktop update control, its release notes, the "update everything" run and the
//! connect screen's update of an outdated server. Fake updaters and fake servers only.
use crate::support::DESKTOP;
use futures::FutureExt;
use futures::future::LocalBoxFuture;
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::rc::Rc;
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    testing::{CallKind, environment::FakeEnvironment},
};
use t3_contracts::ipc::{
    DesktopUpdateActionResultSchema, DesktopUpdateCheckResultSchema, DesktopUpdateStateSchema,
};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;
use t3_ui::screens::desktop_update::{DesktopUpdateActions, DesktopUpdateHandle};
use t3_ui::ui::toast::{Position, toast_provider};

fn desktop_state(status: &str, extra: Value) -> DesktopUpdateStateSchema {
    let mut state = json!({
        "enabled": true, "status": status, "channel": "latest", "currentVersion": "1.0.0",
        "hostArch": "x64", "appArch": "x64", "runningUnderArm64Translation": false,
        "availableVersion": null, "downloadedVersion": null, "releaseNotes": [],
        "omittedReleaseCount": 0, "downloadPercent": null, "checkedAt": null, "message": null,
        "errorContext": null, "canRetry": false
    });
    if let (Some(state), Some(extra)) = (state.as_object_mut(), extra.as_object()) {
        state.extend(extra.clone());
    }
    serde_json::from_value(state).expect("desktop update state")
}

/// The shell's updater: records what it was asked, answers as a successful updater does.
struct FakeDesktop {
    calls: Rc<RefCell<Vec<String>>>,
    state: Signal<Option<DesktopUpdateStateSchema>>,
}

impl DesktopUpdateActions for FakeDesktop {
    fn check(&self) -> LocalBoxFuture<'static, Result<DesktopUpdateCheckResultSchema, String>> {
        self.calls.borrow_mut().push("check".into());
        let state = self.state.get_untracked().expect("state");
        async move {
            Ok(DesktopUpdateCheckResultSchema {
                checked: true,
                state,
            })
        }
        .boxed_local()
    }
    fn download(&self) -> LocalBoxFuture<'static, Result<DesktopUpdateActionResultSchema, String>> {
        self.calls.borrow_mut().push("download".into());
        let downloaded = desktop_state(
            "downloaded",
            json!({"availableVersion":"1.2.0","downloadedVersion":"1.2.0"}),
        );
        self.state.set(Some(downloaded.clone()));
        async move {
            Ok(DesktopUpdateActionResultSchema {
                accepted: true,
                completed: true,
                state: downloaded,
            })
        }
        .boxed_local()
    }
    fn install(
        &self,
        expected: Option<String>,
    ) -> LocalBoxFuture<'static, Result<DesktopUpdateActionResultSchema, String>> {
        self.calls
            .borrow_mut()
            .push(format!("install {}", expected.unwrap_or_default()));
        let state = self.state.get_untracked().expect("state");
        async move {
            Ok(DesktopUpdateActionResultSchema {
                accepted: true,
                completed: true,
                state,
            })
        }
        .boxed_local()
    }
}

fn spawner() -> Spawner {
    let owner = Owner::current();
    Rc::new(move |future| {
        owner.run(|| {
            spawn(future);
        })
    })
}

const HOSTILE_ITEMS: &[&str] = &[
    "**Composer** keeps drafts across restarts",
    "Read the [docs](https://example.com/docs)",
    "Do not [click](javascript:alert(1)) here",
    "Raw <img src=x onerror=alert(1)> stays text",
    "Pixel ![tracker](https://evil.test/pixel.png) stays alt text",
    "Local [passwd](file:///etc/passwd) stays text",
];

/// Unsafe link schemes in other spellings; each must stay text.
const HOSTILE_LINKS: &[(&str, &str)] = &[
    ("Mixed [cased](JaVaScRiPt:alert(1)) stays text", "cased"),
    ("Script [vb](vbscript:msgbox(1)) stays text", "vb"),
    (
        "Inline [blob](data:text/html;base64,PHNjcmlwdD4=) stays text",
        "blob",
    ),
    (
        "Auto <javascript:alert(2)> stays text",
        "javascript:alert(2)",
    ),
];

/// Emphasis nested `levels` deep with alternating delimiters: no run of delimiters or brackets
/// gives the depth away before parsing, so only the parsed document's depth budget sees it.
fn alternating_emphasis(levels: usize) -> String {
    let marks = |level: usize| if level.is_multiple_of(2) { '*' } else { '_' };
    let mut text = String::new();
    for level in 0..levels {
        text.push(marks(level));
        text.push_str("x ");
    }
    text.push_str("core");
    for level in (0..levels).rev() {
        text.push_str(" x");
        text.push(marks(level));
    }
    text
}

fn hostile_notes() -> Value {
    let mut items: Vec<Value> = HOSTILE_ITEMS.iter().map(|item| json!(item)).collect();
    items.push(json!(format!("{}deep", ">".repeat(400))));
    items.push(json!(format!("Huge {}", "A".repeat(3 * 1024 * 1024))));
    let mut older = vec![json!("Older change")];
    older.extend(HOSTILE_LINKS.iter().map(|(item, _)| json!(item)));
    older.push(json!(alternating_emphasis(20)));
    let total = older.len();
    let mut releases = vec![
        json!({"version": "1.2.0", "items": items, "totalItems": 30}),
        json!({"version": "1.1.0", "items": older, "totalItems": total}),
    ];
    // A feed of a hundred more releases shows six and counts the rest.
    releases.extend((0..100).map(|n| json!({"version": format!("0.9.{n}"), "items": [format!("Filler {n}")], "totalItems": 1})));
    json!({
        "availableVersion": "1.2.0",
        "releaseNotes": releases,
        "omittedReleaseCount": 2
    })
}

#[derive(Clone, PartialEq, Props)]
struct DesktopProps {
    initial: usize,
}

#[component]
fn DesktopFixture(props: DesktopProps) -> impl IntoElement {
    t3_ui::theme::install(&Default::default());
    let spawn_client = spawner();
    let server = FakeEnvironment::new("machine", spawn_client.clone());
    let client = ClientRuntime::new(
        server.platform(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        spawn_client,
    );
    let states = [
        desktop_state("available", hostile_notes()),
        desktop_state("idle", json!({})),
        desktop_state("checking", json!({})),
        desktop_state(
            "downloading",
            json!({"availableVersion":"1.2.0","downloadPercent":42.7}),
        ),
        desktop_state(
            "downloaded",
            json!({"availableVersion":"1.2.0","downloadedVersion":"1.2.0"}),
        ),
        desktop_state("available", json!({"availableVersion":"1.2.0"})),
        desktop_state(
            "downloaded",
            json!({"availableVersion":"1.2.0","downloadedVersion":"1.2.0","notAppliedVersion":"1.2.0"}),
        ),
        desktop_state(
            "downloaded",
            json!({"availableVersion":"1.3.0","downloadedVersion":"1.3.0","notAppliedVersion":"1.3.0"}),
        ),
    ];
    let state = signal(Some(states[props.initial].clone()));
    let calls = Rc::new(RefCell::new(Vec::new()));
    provide_context(DesktopUpdateHandle {
        state,
        actions: Rc::new(FakeDesktop {
            calls: calls.clone(),
            state,
        }),
    });
    for (index, key) in ["1", "2", "3", "4", "5", "6", "7", "8"]
        .into_iter()
        .enumerate()
    {
        let next = states[index].clone();
        on_key(&format!("ctrl+shift+{key}"), move |_| {
            state.set(Some(next.clone()))
        });
    }
    let seen = signal(String::new());
    on_key("ctrl+shift+w", move |_| seen.set(calls.borrow().join(", ")));
    toast_provider(
        view()
            .flex_1()
            .child(t3_ui::screens::update_everything::sidebar_update_control(
                &client,
                Some("1.0.0"),
            ))
            .child(text(move || seen.get()))
            .child(t3_ui::ui::confirm::confirm_dialog_host()),
        Position::TopRight,
    )
}

fn desktop(initial: usize) -> Headless {
    let mut config = EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        ..EngineConfig::new(Root::new::<DesktopFixture>(move || DesktopProps {
            initial,
        }))
    };
    config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    config.environment.os = nsh_core::platform::Os::Linux;
    Headless::start(config).expect("headless desktop update")
}

#[test]
fn release_notes_show_hostile_markdown_inertly() {
    let mut app = desktop(0);
    app.wait_for("id:desktop-update-icon-available")
        .expect("available icon");
    app.hover("id:sidebar-update-button").expect("hover");
    app.wait_for("What's changed").expect("release notes");
    assert!(app.screen().shows("Update ready to download"));
    assert!(app.screen().shows("Changes in 1.1.0"));
    // Every link leaves its text and opens nothing, a web link too (`releaseNotes.ts`).
    assert_eq!(app.screen().count("role:link"), Ok(0));
    for inert in ["docs", "click", "passwd"] {
        assert_eq!(
            app.screen().count(&format!("role:link[{inert}]")),
            Ok(0),
            "{inert} stayed a link"
        );
        assert_eq!(
            app.screen().count(&format!("text:/{inert}/")),
            Ok(1),
            "{inert} text"
        );
    }
    // Raw HTML is text, an image is its alt text, deep nesting is shown as written.
    assert_eq!(
        app.screen()
            .count("text:/<img src=x onerror=alert\\(1\\)>/"),
        Ok(1)
    );
    assert_eq!(app.screen().count("text:/tracker/"), Ok(1));
    assert_eq!(app.screen().count("text:/^>{400}deep$/"), Ok(1));
    for (_, inert) in HOSTILE_LINKS {
        assert_eq!(
            app.screen().count(&format!("role:link[{inert}]")),
            Ok(0),
            "{inert} stayed a link"
        );
        assert_eq!(
            app.screen()
                .count(&format!("text:/{}/", regex_escape(inert))),
            Ok(1),
            "{inert} text"
        );
    }
    // Nesting past the parsed document's budget is shown as written, not built.
    assert_eq!(
        app.screen().count(&format!(
            "text:/^{}$/",
            regex_escape(&alternating_emphasis(20))
        )),
        Ok(1)
    );
    // Six releases of 102: the other 96 join the feed's 2 on GitHub.
    assert!(app.screen().shows("Filler 3"));
    assert!(!app.screen().shows("Filler 4"));
    // The 3 MiB entry is cut to its budget.
    assert_eq!(app.screen().count("text:/^Huge A{900,1000}…$/"), Ok(1));
    // 30 entries, 8 shown: the rest are on GitHub; so are the 2 older releases.
    assert!(app.screen().shows("22 more changes on GitHub"));
    assert!(app.screen().shows("98 older releases on GitHub"));
    assert!(app.screen().shows("View release on GitHub"));

    app.press("role:link[click]").ok();
    app.press("role:link[docs]").ok();
    app.press("role:button[22 more changes on GitHub]")
        .expect("open the release");
    app.settle();
    assert_eq!(
        app.screen().opened_urls(),
        ["https://github.com/pingdotgg/t3code/releases/tag/v1.2.0".to_owned()]
    );
}

fn regex_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 2);
    for c in text.chars() {
        if "\\.+*?()|[]{}^$/".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[test]
fn desktop_update_icon_follows_each_state() {
    let mut app = desktop(1);
    for (key, id, label) in [
        ("2", "idle", "Check for updates"),
        ("3", "checking", "Checking for updates…"),
        ("4", "downloading", "Downloading update (42%)"),
        (
            "5",
            "downloaded",
            "Update 1.2.0 downloaded. Click to restart and install.",
        ),
        ("6", "available", "Update 1.2.0 ready to download"),
    ] {
        app.press_key(&format!("ctrl+shift+{key}")).expect("state");
        app.wait_for(&format!("id:desktop-update-icon-{id}"))
            .unwrap_or_else(|error| panic!("{id}: {error}"));
        assert_eq!(
            app.screen().count(&format!("label:{label}")),
            Ok(1),
            "{id} label"
        );
    }
}

#[test]
fn a_finished_download_toasts_and_install_asks_first() {
    let mut app = desktop(5);
    app.wait_for("id:desktop-update-icon-available")
        .expect("available");
    app.press("id:sidebar-update-button").expect("download");
    app.wait_for("Update downloaded").expect("downloaded toast");
    assert!(
        app.screen()
            .shows("Restart the app from the update button to install it.")
    );
    app.wait_for("id:desktop-update-icon-downloaded")
        .expect("downloaded icon");
    app.press("role:button[Read more]").expect("read more");
    app.settle();
    assert_eq!(
        app.screen().opened_urls(),
        ["https://github.com/pingdotgg/t3code/releases/tag/v1.2.0".to_owned()]
    );
    app.press("id:sidebar-update-button").expect("install");
    app.wait_for("role:alertdialog")
        .expect("install confirmation");
    app.press_key("ctrl+shift+w").expect("inspect");
    app.wait_for("download")
        .expect("not installed before confirming");
    app.press("role:alertdialog >> role:button[Confirm]")
        .or_else(|_| app.press("role:alertdialog >> role:button[OK]"))
        .expect("confirm install");
    app.press_key("ctrl+shift+w").expect("inspect");
    app.wait_for("download, install 1.2.0")
        .expect("installed the downloaded version");
}

#[test]
fn an_update_that_did_not_apply_says_so_once_per_version() {
    let mut app = desktop(1);
    app.wait_for("id:desktop-update-icon-idle").expect("idle");
    app.press_key("ctrl+shift+7").expect("1.2.0 did not apply");
    app.wait_for("Update did not apply").expect("notice");
    assert!(
        app.screen()
            .shows("T3 Code is still on 1.0.0. Install 1.2.0 again from the update button.")
    );
    // The updater repeating the same version does not repeat the notice.
    app.press_key("ctrl+shift+2").expect("idle");
    app.press_key("ctrl+shift+7").expect("1.2.0 again");
    app.settle();
    assert_eq!(app.screen().count("text:/^Update did not apply$/"), Ok(1));
    // A later version that does not apply says so again.
    app.press_key("ctrl+shift+8").expect("1.3.0 did not apply");
    app.wait_for("T3 Code is still on 1.0.0. Install 1.3.0 again from the update button.")
        .expect("second notice");
}

const ARCHITECTURE_WARNING: &str = "Intel build on Apple Silicon";

#[component]
fn ArchitectureFixture() -> impl IntoElement {
    use t3_ui::runtime::{Rt, host::Choice};
    use t3_ui::state::{
        nav::{Navigator, Route},
        panels::Panels,
    };

    t3_ui::theme::install(&Default::default());
    let store = ClientStore::default();
    let spawn_client = spawner();
    let server = FakeEnvironment::new("machine", spawn_client.clone());
    let client = ClientRuntime::new(
        server.platform(),
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawn_client,
    );
    provide_context(Rt::new(store, Rc::new(client), Choice::Client));
    provide_context(Navigator::new(Route::Home));
    provide_context(Panels::new());

    let state = signal(None);
    provide_context(DesktopUpdateHandle {
        state,
        actions: Rc::new(FakeDesktop {
            calls: Rc::default(),
            state,
        }),
    });
    let states = [
        desktop_state("idle", json!({"hostArch":"arm64","appArch":"x64"})),
        desktop_state(
            "available",
            json!({"hostArch":"arm64","appArch":"x64","availableVersion":"1.2.0"}),
        ),
        desktop_state(
            "downloaded",
            json!({"hostArch":"arm64","appArch":"x64","availableVersion":"1.2.0","downloadedVersion":"1.2.0"}),
        ),
        desktop_state("idle", json!({"hostArch":"arm64","appArch":"arm64"})),
        desktop_state("idle", json!({"hostArch":"x64","appArch":"x64"})),
    ];
    for (index, next) in states.into_iter().enumerate() {
        on_key(&format!("ctrl+shift+{}", index + 1), move |_| {
            state.set(Some(next.clone()));
        });
    }
    view()
        .w(px(300.0))
        .h_full()
        .child(t3_ui::screens::sidebar::sidebar())
}

#[test]
fn the_sidebar_warns_only_on_apple_silicon_running_the_intel_build() {
    let mut config = EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        ..EngineConfig::new(Root::of::<ArchitectureFixture>())
    };
    config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    config.environment.os = nsh_core::platform::Os::MacOs;
    let mut app = Headless::start(config).expect("headless sidebar");
    app.wait_for("id:sidebar-chrome-footer")
        .expect("sidebar footer");
    let warning = format!("id:sidebar-chrome-footer >> role:alert >> text:{ARCHITECTURE_WARNING}");
    assert_eq!(app.screen().count(&warning), Ok(0));
    for (key, update_copy) in [
        (
            "1",
            "The next app update will replace it with the native Apple Silicon build.",
        ),
        (
            "2",
            "Download the available update to switch to the native Apple Silicon build.",
        ),
        (
            "3",
            "Restart to install the downloaded Apple Silicon build.",
        ),
    ] {
        app.press_key(&format!("ctrl+shift+{key}"))
            .expect("updater state changed");
        app.wait_for(&warning)
            .expect("architecture warning in the footer");
        let description = format!(
            "This Mac has Apple Silicon, but T3 Code is still running the Intel build under Rosetta. {update_copy}"
        );
        app.wait_for(&format!(
            "id:sidebar-chrome-footer >> role:alert >> text:{description}"
        ))
        .expect("wording follows the updater state");
    }
    for key in ["4", "5"] {
        app.press_key(&format!("ctrl+shift+{key}"))
            .expect("native app");
        assert_eq!(app.screen().count(&warning), Ok(0));
    }
}

const MANAGED_UPDATE: &str = "server.updateServerWithProgress";
const LIFECYCLE: &str = "subscribeServerLifecycle";
const PROVIDER_UPDATE: &str = "server.updateProvider";

fn ready(environment: &str, version: &str, restarted: bool, outcome: Value) -> Value {
    let at = if restarted {
        "2026-11-30T00:00:02Z"
    } else {
        "2026-11-30T00:00:01Z"
    };
    let mut ready = json!({
        "type":"ready", "version":1, "sequence":2,
        "payload":{"at":at,"environment":{"environmentId":environment,"label":"Fake host",
            "platform":{"os":"linux","arch":"x64"},"serverVersion":version,
            "orchestrationProtocolVersion":2,"capabilities":{}}}
    });
    if !outcome.is_null() {
        ready["payload"]["updateOutcome"] = outcome;
    }
    ready
}

fn provider(version: &str, latest: &str) -> Value {
    json!({"instanceId":"codex","driver":"codex","enabled":true,"installed":true,"version":version,"status":"ready","auth":{"status":"authenticated"},"checkedAt":"2026-06-20T00:00:00Z","models":[],"skills":[],"slashCommands":[],"versionAdvisory":{"status":"behind_latest","currentVersion":version,"latestVersion":latest,"updateCommand":"managed update","canUpdate":true,"checkedAt":null,"message":null}})
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum RunScenario {
    AllSucceed,
    OneFails,
    Cancel,
    Unreachable,
    /// Two update controls (the sidebar's and a second mount) share one run.
    TwoControls,
    WithDesktop,
}

#[derive(Clone, PartialEq, Props)]
struct RunProps {
    scenario: usize,
}

/// A managed server that updates over its progress stream; `serverSelfUpdate` absent when not.
fn managed_server(server: &FakeEnvironment, id: &str, label: &str, self_update: bool) {
    server.set_label(label);
    server.set_permissions(&[
        "orchestration:read",
        "environment:maintain",
        "providers:manage",
    ]);
    server.edit_config(|config| {
        config["environment"]["serverVersion"] = json!("1.0.0");
        config["environment"]["databaseMigration"] = json!(91);
        if self_update {
            config["environment"]["capabilities"]["serverSelfUpdate"] = json!("boot-service");
            config["environment"]["capabilities"]["serverSelfUpdateProgress"] = json!(true);
        }
        config["providers"] = json!([]);
    });
    server.register(MANAGED_UPDATE, CallKind::Stream);
    server.register(LIFECYCLE, CallKind::Stream);
    server.register("server.refreshProviders", CallKind::Unary);
    server.register(PROVIDER_UPDATE, CallKind::Unary);
    server.set_lifecycle_ready(ready(id, "1.0.0", false, json!(null)));
}

#[component]
fn RunFixture(props: RunProps) -> impl IntoElement {
    use futures::StreamExt;
    use t3_client::connection::Phase;
    t3_ui::theme::install(&Default::default());
    let scenario = [
        RunScenario::AllSucceed,
        RunScenario::OneFails,
        RunScenario::Cancel,
        RunScenario::Unreachable,
        RunScenario::TwoControls,
        RunScenario::WithDesktop,
    ][props.scenario];
    let spawn_client = spawner();
    let alpha = FakeEnvironment::new("alpha", spawn_client.clone());
    let beta = FakeEnvironment::at_origin("beta", "https://beta.test", spawn_client.clone());
    let gamma = FakeEnvironment::at_origin("gamma", "https://gamma.test", spawn_client.clone());
    let cancel = scenario == RunScenario::Cancel;
    managed_server(&alpha, "alpha", "Alpha", !cancel);
    managed_server(&beta, "beta", "Beta", true);
    managed_server(&gamma, "gamma", "Gamma", true);
    alpha.edit_config(|config| config["providers"] = json!([provider("1.0.0", "2.0.0")]));
    let mut settled = provider("2.0.0", "2.0.0");
    settled["installedVersion"] = json!("2.0.0");
    settled["versionAdvisory"]["status"] = json!("current");
    settled["updateState"] = json!({"status":"succeeded","startedAt":null,"finishedAt":null,"message":null,"output":null});
    alpha.reply(
        "server.refreshProviders",
        Ok(json!({"providers":[provider("1.0.0", "2.0.0")]})),
    );
    let provider_reply = stored(Some(alpha.defer_reply(PROVIDER_UPDATE)));
    let alpha_streams = stored(vec![
        alpha.stream_results(MANAGED_UPDATE),
        alpha.stream_results(MANAGED_UPDATE),
    ]);
    let beta_stream = stored(Some(beta.stream_results(MANAGED_UPDATE)));
    // Gamma never finishes connecting: it is not reachable.
    let hold_gamma = stored(Some(gamma.defer_socket()));
    let mut platform = alpha.platform().with_environment(&beta);
    if scenario == RunScenario::Unreachable {
        platform = platform.with_environment(&gamma);
    }
    let clock = platform.fake.clone();
    let client = ClientRuntime::new(
        platform,
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        spawn_client.clone(),
    );
    let mut pairings = vec![client.pair(alpha.pairing())];
    if !cancel {
        pairings.push(client.pair(beta.pairing()));
    }
    if scenario == RunScenario::Unreachable {
        pairings.push(client.pair(gamma.pairing()));
    }
    spawn_client(
        async move {
            for pairing in pairings {
                pairing.await.expect("pair");
            }
        }
        .boxed_local(),
    );
    let _ = hold_gamma;
    let desktop_calls = Rc::new(RefCell::new(Vec::<String>::new()));
    if cancel || scenario == RunScenario::WithDesktop {
        let version = if cancel { "1.2.0" } else { "1.1.0" };
        let downloaded = desktop_state(
            "downloaded",
            json!({"availableVersion":version,"downloadedVersion":version}),
        );
        let state = signal(Some(downloaded.clone()));
        on_key("ctrl+shift+u", move |_| {
            state.set(Some(desktop_state(
                "available",
                json!({"availableVersion":version}),
            )));
        });
        on_key("ctrl+shift+y", move |_| state.set(Some(downloaded.clone())));
        provide_context(DesktopUpdateHandle {
            state,
            actions: Rc::new(FakeDesktop {
                calls: desktop_calls.clone(),
                state,
            }),
        });
    }

    let seen = signal(String::new());
    on_key("ctrl+shift+p", move |_| {
        let reply = provider_reply.replace(None).expect("held provider update");
        reply
            .send(Ok(json!({"providers":[settled.clone()]})))
            .expect("provider reply");
    });
    let wire = (alpha.clone(), beta.clone(), gamma.clone());
    let desktop_wire = desktop_calls.clone();
    on_key("ctrl+shift+n", move |_| {
        let (alpha, beta, _) = &wire;
        assert!(
            alpha.calls(MANAGED_UPDATE).is_empty(),
            "alpha waited for providers"
        );
        assert!(
            beta.calls(MANAGED_UPDATE).is_empty(),
            "beta waited for providers"
        );
        if alpha.calls(PROVIDER_UPDATE).len() == 1 {
            seen.set("Providers first".into());
        }
    });
    let wire = (alpha.clone(), beta.clone(), gamma.clone());
    let counted = alpha.clone();
    on_key("ctrl+shift+k", move |_| {
        seen.set(format!(
            "provider updates {}",
            counted.calls(PROVIDER_UPDATE).len()
        ))
    });
    on_key("ctrl+shift+z", move |_| {
        let (alpha, beta, gamma) = &wire;
        for server in [alpha, beta, gamma] {
            assert!(server.calls(PROVIDER_UPDATE).is_empty());
            assert!(server.calls(MANAGED_UPDATE).is_empty());
        }
        assert!(
            desktop_wire.borrow().is_empty(),
            "{:?}",
            desktop_wire.borrow()
        );
        seen.set("Nothing sent".into());
    });
    let desktop_wire = desktop_calls.clone();
    on_key("ctrl+shift+d", move |_| {
        let calls = desktop_wire.borrow();
        seen.set(if calls.is_empty() {
            "desktop calls: none".into()
        } else {
            format!("desktop calls: {}", calls.join(","))
        });
    });
    let wire = (alpha.clone(), beta.clone(), gamma.clone());
    let desktop_wire = desktop_calls.clone();
    on_key("ctrl+shift+i", move |_| {
        let (alpha, beta, gamma) = &wire;
        let expected = json!({"targetVersion":"1.1.0"});
        let alpha_calls = alpha.calls(MANAGED_UPDATE);
        assert!(
            alpha_calls.iter().all(|call| *call == expected),
            "{alpha_calls:?}"
        );
        assert_eq!(beta.calls(MANAGED_UPDATE), std::slice::from_ref(&expected));
        assert!(
            gamma.calls(MANAGED_UPDATE).is_empty(),
            "gamma was unreachable"
        );
        seen.set(format!(
            "alpha {} beta {} desktop {}",
            alpha_calls.len(),
            beta.calls(MANAGED_UPDATE).len(),
            desktop_wire.borrow().join(",")
        ));
    });
    let complete = |version: &str| json!({"type":"complete","result":{"method":"boot-service","targetVersion":version,"updateId":"trial"}});
    on_key("ctrl+shift+c", move |_| {
        let stream = alpha_streams.with(|streams| streams[0].clone());
        stream
            .unbounded_send(Ok(complete("1.1.0")))
            .expect("alpha accepted");
    });
    on_key("ctrl+shift+g", move |_| {
        let stream = alpha_streams.with(|streams| streams[1].clone());
        stream
            .unbounded_send(Ok(complete("1.1.0")))
            .expect("alpha retry accepted");
    });
    on_key("ctrl+shift+f", move |_| {
        let stream = alpha_streams.with(|streams| streams[0].clone());
        stream
            .unbounded_send(Err(json!({"_tag":"ServerSelfUpdateError","reason":"Archive checksum verification failed."})))
            .expect("alpha failure");
    });
    on_key("ctrl+shift+e", move |_| {
        let stream = beta_stream.replace(None).expect("beta update");
        stream
            .unbounded_send(Ok(complete("1.1.0")))
            .expect("beta accepted");
    });
    on_key("ctrl+shift+b", move |_| {
        let stream = alpha_streams.with(|streams| streams[0].clone());
        stream
            .unbounded_send(Ok(json!({"type":"progress","stage":"installing"})))
            .expect("alpha installing");
    });
    let restart = |server: &FakeEnvironment, id: &'static str| {
        let server = server.clone();
        move |_: &_| {
            server.edit_config(|config| config["environment"]["serverVersion"] = json!("1.1.0"));
            server.set_lifecycle_ready(ready(
                id,
                "1.1.0",
                true,
                json!({"id":"trial","status":"committed","fromVersion":"1.0.0","targetVersion":"1.1.0"}),
            ));
            server.disconnect_sockets();
        }
    };
    on_key("ctrl+shift+r", restart(&alpha, "alpha"));
    on_key("ctrl+shift+t", restart(&beta, "beta"));
    let advance = clock.clone();
    on_key("ctrl+shift+a", move |_| advance.advance(60_000));
    let [alpha_stage, beta_stage] = ["alpha", "beta"].map(|id| {
        use t3_client::services::updates::{ServerUpdateStage, ServerUpdateState};
        let state = client
            .server_updates()
            .state(t3_client::types::EnvironmentId(id.into()));
        let mut observe = state.observe(0);
        let current = signal(String::new());
        spawn(async move {
            while observe.next().await.is_some() {
                let label = match state.snapshot().value.as_deref() {
                    Some(ServerUpdateState::Running {
                        stage: ServerUpdateStage::Resuming,
                        ..
                    }) => "resuming",
                    Some(ServerUpdateState::Running {
                        stage: ServerUpdateStage::Installing,
                        ..
                    }) => "installing",
                    Some(ServerUpdateState::Running { .. }) => "downloading",
                    Some(ServerUpdateState::Failed { .. }) => "failed",
                    Some(ServerUpdateState::Succeeded { .. }) => "succeeded",
                    _ => "idle",
                };
                current.set(format!("{id} {label}"));
            }
        });
        current
    });
    let mut changes = client.changes();
    let connection = client.clone();
    spawn(async move {
        let mut backoff = std::collections::BTreeSet::new();
        while changes.next().await.is_some() {
            for entry in connection.environments() {
                if entry.state.phase == Phase::Backoff {
                    if backoff.insert(entry.id.clone()) {
                        clock.advance(1_000);
                    }
                } else {
                    backoff.remove(&entry.id);
                }
            }
        }
    });
    let second = (scenario == RunScenario::TwoControls)
        .then(|| t3_ui::screens::update_everything::sidebar_update_control(&client, Some("1.1.0")));
    toast_provider(
        view()
            .flex_1()
            .child(t3_ui::screens::update_everything::sidebar_update_control(
                &client,
                Some("1.1.0"),
            ))
            .child(second)
            .child(text(move || seen.get()))
            .child(text(move || alpha_stage.get()))
            .child(text(move || beta_stage.get())),
        Position::TopRight,
    )
}

fn run_app(scenario: RunScenario) -> Headless {
    let mut config = EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        ..EngineConfig::new(Root::new::<RunFixture>(move || RunProps {
            scenario: scenario as usize,
        }))
    };
    if scenario == RunScenario::WithDesktop {
        config.clock = nsh_engine::Clock::manual(std::time::SystemTime::UNIX_EPOCH);
    }
    config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    config.environment.os = nsh_core::platform::Os::Linux;
    Headless::start(config).expect("headless update everything")
}

fn review(app: &mut Headless, title: &str) {
    app.wait_for(&format!("label:{title}"))
        .expect("everything offered");
    app.press("id:sidebar-update-button").expect("review");
    app.wait_for("role:alertdialog").expect("confirmation");
}

fn confirm_and_order_providers_first(app: &mut Headless) {
    app.press("role:alertdialog >> role:button[Update]")
        .expect("confirm");
    app.wait_for("id:sidebar-update-capsule").expect("capsule");
    for _ in 0..50 {
        app.press_key("ctrl+shift+n").expect("inspect order");
        if app.screen().shows("Providers first") {
            break;
        }
        app.wait(std::time::Duration::from_millis(100))
            .expect("provider update sent");
    }
    app.wait_for("Providers first")
        .expect("providers before servers");
    app.press_key("ctrl+shift+p").expect("provider installed");
}

#[test]
fn update_everything_updates_providers_then_every_server() {
    let mut app = run_app(RunScenario::AllSucceed);
    review(&mut app, "Update 2 servers and 1 provider");
    assert!(app.screen().shows("Update 2 machines?"));
    assert!(app.screen().shows("T3 Code 1.1.0 · 1 provider update"));
    assert_eq!(app.screen().count("role:alertdialog >> text:Server"), Ok(2));
    assert!(app.screen().shows("Alpha") && app.screen().shows("Beta"));
    confirm_and_order_providers_first(&mut app);
    app.press_key("ctrl+shift+c").expect("alpha accepted");
    app.wait_for("alpha resuming").expect("alpha handed off");
    app.press_key("ctrl+shift+r").expect("alpha restarts");
    app.wait_for("alpha succeeded").expect("alpha back");
    app.press_key("ctrl+shift+e").expect("beta accepted");
    app.wait_for("beta resuming").expect("beta handed off");
    app.press_key("ctrl+shift+t").expect("beta restarts");
    app.wait_for("Updated 2 servers and 1 provider")
        .expect("one result for the run");
    app.wait_for_gone(
        "id:sidebar-update-capsule",
        std::time::Duration::from_secs(5),
    )
    .expect("a finished run closes");
    app.press_key("ctrl+shift+i").expect("inspect");
    app.wait_for("alpha 1 beta 1 desktop ")
        .expect("each server once");
}

/// Two confirmation dialogs open at once (two mounts of the control) start one run between them.
#[test]
fn two_confirmations_start_one_run() {
    let mut app = run_app(RunScenario::TwoControls);
    app.wait_for("label:Update 2 servers and 1 provider >> nth=1")
        .expect("both controls offer everything");
    app.press("id:sidebar-update-button >> nth=0")
        .expect("first review");
    app.wait_for("role:alertdialog")
        .expect("first confirmation");
    app.press("id:sidebar-update-button >> nth=1")
        .expect("second review");
    assert_eq!(app.screen().count("role:alertdialog"), Ok(2));
    app.press("role:alertdialog >> role:button[Update] >> nth=0")
        .expect("first confirm");
    app.settle();
    app.press("role:alertdialog >> role:button[Update]")
        .expect("second confirm");
    app.settle();
    for _ in 0..50 {
        app.press_key("ctrl+shift+n").expect("inspect order");
        if app.screen().shows("Providers first") {
            break;
        }
        app.wait(std::time::Duration::from_millis(100))
            .expect("provider update sent");
    }
    app.wait_for("Providers first").expect("one run started");
    app.settle();
    app.press_key("ctrl+shift+k")
        .expect("count provider updates");
    app.wait_for("provider updates 1")
        .expect("the second confirmation started nothing");
}

#[test]
fn a_failed_server_leaves_the_others_and_offers_retry() {
    let mut app = run_app(RunScenario::OneFails);
    review(&mut app, "Update 2 servers and 1 provider");
    confirm_and_order_providers_first(&mut app);
    app.press_key("ctrl+shift+f").expect("alpha fails");
    app.wait_for("alpha failed").expect("alpha failed");
    app.press_key("ctrl+shift+e").expect("beta accepted");
    app.wait_for("beta resuming").expect("beta handed off");
    app.press_key("ctrl+shift+t").expect("beta restarts");
    app.wait_for("Updated 1 server and 1 provider")
        .expect("partial success");
    assert_eq!(
        app.screen()
            .count("text:/Alpha: Archive checksum verification failed\\./"),
        Ok(1)
    );
    app.wait_for("Alpha failed")
        .expect("capsule names the failure");
    app.press("id:sidebar-update-capsule >> role:button[Retry]")
        .expect("retry");
    app.wait_for("0 of 1 updated")
        .or_else(|_| app.wait_for("1 of 2 updated"))
        .expect("retrying");
    app.press_key("ctrl+shift+g")
        .expect("alpha accepted on retry");
    app.wait_for("alpha resuming")
        .expect("alpha handed off again");
    app.press_key("ctrl+shift+r").expect("alpha restarts");
    app.wait_for_gone(
        "id:sidebar-update-capsule",
        std::time::Duration::from_secs(5),
    )
    .expect("retried run closes");
    app.press_key("ctrl+shift+i").expect("inspect");
    app.wait_for("alpha 2 beta 1 desktop ")
        .expect("only alpha retried");
}

#[test]
fn the_countdown_waits_for_every_server_handoff_before_the_servers_reconnect() {
    let mut app = run_app(RunScenario::WithDesktop);
    review(&mut app, "Update this app, 2 servers, and 1 provider");
    confirm_and_order_providers_first(&mut app);
    app.press_key("ctrl+shift+b").expect("alpha installing");
    app.wait_for("alpha installing")
        .expect("alpha has not handed off");
    app.wait_for("beta downloading")
        .expect("beta has not handed off");
    let countdown = "id:sidebar-update-capsule >> role:button[/^Restart in [0-9]+s$/]";
    assert_eq!(app.screen().count(countdown), Ok(0));

    app.press_key("ctrl+shift+c").expect("alpha accepted");
    app.wait_for("alpha resuming").expect("alpha handed off");
    assert_eq!(
        app.screen().count(countdown),
        Ok(0),
        "beta has not handed off"
    );

    app.press_key("ctrl+shift+e").expect("beta accepted");
    app.wait_for("beta resuming").expect("beta handed off");
    app.wait_for("Restart in 5s")
        .expect("countdown starts before either server reconnects");
    app.press("id:sidebar-update-capsule >> role:button[Later]")
        .expect("postpone");

    app.press_key("ctrl+shift+r").expect("alpha restarts");
    app.wait_for("alpha succeeded")
        .expect("still tracking alpha");
    app.press_key("ctrl+shift+t").expect("beta restarts");
    app.wait_for("Updated 2 servers and 1 provider")
        .expect("still reporting both results");
}

#[test]
fn a_server_that_finishes_during_the_countdown_settles_before_the_restart() {
    let mut app = run_app(RunScenario::WithDesktop);
    review(&mut app, "Update this app, 2 servers, and 1 provider");
    confirm_and_order_providers_first(&mut app);
    app.press_key("ctrl+shift+c").expect("alpha accepted");
    app.wait_for("alpha resuming").expect("alpha handed off");
    app.press_key("ctrl+shift+e").expect("beta accepted");
    app.wait_for("beta resuming").expect("beta handed off");
    app.wait_for("Restart in 5s").expect("countdown");
    app.press_key("ctrl+shift+r").expect("alpha restarts");
    app.wait_for("alpha succeeded")
        .expect("alpha back during the countdown");
    app.press("id:sidebar-update-capsule >> role:button >> nth=0")
        .expect("open update progress during the countdown");
    app.wait_for("role:dialog >> text:done")
        .expect("alpha settles while the countdown runs");
    assert_eq!(app.screen().count("role:dialog >> text:done"), Ok(1));
    assert!(app.screen().shows("Restart in 5s"), "still counting down");
}

#[test]
fn later_keeps_restart_to_update_in_the_capsule_when_a_server_failed() {
    let mut app = run_app(RunScenario::WithDesktop);
    review(&mut app, "Update this app, 2 servers, and 1 provider");
    confirm_and_order_providers_first(&mut app);
    app.press_key("ctrl+shift+f").expect("alpha fails");
    app.wait_for("alpha failed")
        .expect("a finished failure counts as handed off");
    app.press("id:sidebar-update-capsule >> role:button >> nth=0")
        .expect("open update progress during the run");
    let restart = "role:button[Restart to update]";
    assert_eq!(app.screen().count(restart), Ok(0));
    assert!(app.screen().shows("restarts after the servers"));
    app.press_key("Escape").expect("close update progress");
    app.wait_for_gone("role:dialog", std::time::Duration::from_secs(2))
        .expect("update progress closed");
    app.press_key("ctrl+shift+e").expect("beta accepted");
    app.wait_for("beta resuming").expect("beta handed off");
    app.press_key("ctrl+shift+t").expect("beta restarts");
    app.wait_for("Restart in 5s")
        .expect("countdown even with one failed server");
    app.press("id:sidebar-update-capsule >> role:button[Later]")
        .expect("postpone");
    app.wait_for("Alpha failed")
        .expect("failure keeps the capsule open");
    app.press("role:button[Alpha failed]")
        .expect("open update progress");
    app.wait_for(restart)
        .expect("the postponed install is offered");
    assert!(app.screen().shows("This app"));
    app.press_key("ctrl+shift+u")
        .expect("updater no longer has a download");
    assert_eq!(app.screen().count(restart), Ok(0));
    app.press_key("ctrl+shift+y")
        .expect("updater offers the download again");
    app.press(restart).expect("restart by hand");
    app.press_key("ctrl+shift+d").expect("inspect the updater");
    app.wait_for("desktop calls: install 1.1.0")
        .expect("one install of the offered version");
}

#[test]
fn cancel_sends_nothing_and_later_keeps_this_app() {
    let mut app = run_app(RunScenario::Cancel);
    app.wait_for("label:Update this app and 1 provider")
        .expect("this app and a provider");
    app.press("id:sidebar-update-button").expect("review");
    app.wait_for("role:alertdialog").expect("confirmation");
    assert!(app.screen().shows("This app"));
    assert!(app.screen().shows("restarts last"));
    assert!(app.screen().shows("1 skipped"));
    app.press("role:alertdialog >> role:button[Cancel]")
        .expect("cancel");
    app.wait_for_gone("role:alertdialog", std::time::Duration::from_secs(2))
        .expect("closed");
    app.press_key("ctrl+shift+z").expect("inspect");
    app.wait_for("Nothing sent").expect("cancel sends nothing");

    app.press("id:sidebar-update-button").expect("review again");
    app.press("role:alertdialog >> role:button[Update]")
        .expect("confirm");
    app.press_key("ctrl+shift+p").expect("provider installed");
    app.wait_for("Restart in 5s").expect("countdown");
    app.press("id:sidebar-update-capsule >> role:button[Later]")
        .expect("postpone");
    app.wait_for("Updated 1 provider")
        .expect("result without this app");
    app.wait(std::time::Duration::from_secs(6))
        .expect("past the countdown");
    assert!(!app.screen().shows("Restarting…"));
    app.press_key("ctrl+shift+d").expect("inspect the updater");
    app.wait_for("desktop calls: none")
        .expect("this app was not installed");
}

#[test]
fn an_unreachable_server_is_skipped_and_the_rest_update() {
    let mut app = run_app(RunScenario::Unreachable);
    review(&mut app, "Update 2 servers and 1 provider");
    app.press("role:alertdialog >> role:button[1 skipped]")
        .expect("show skipped");
    app.wait_for("Gamma").expect("skipped machine");
    assert!(app.screen().shows("not connected"));
    confirm_and_order_providers_first(&mut app);
    app.press_key("ctrl+shift+c").expect("alpha accepted");
    app.wait_for("alpha resuming").expect("alpha handed off");
    app.press_key("ctrl+shift+r").expect("alpha restarts");
    app.wait_for("alpha succeeded").expect("alpha back");
    app.press_key("ctrl+shift+e").expect("beta accepted");
    app.wait_for("beta resuming").expect("beta handed off");
    app.press_key("ctrl+shift+t").expect("beta restarts");
    app.wait_for("Updated 2 servers and 1 provider")
        .expect("the reachable machines updated");
    app.press_key("ctrl+shift+i").expect("inspect");
    app.wait_for("alpha 1 beta 1 desktop ")
        .expect("gamma untouched");
}

#[derive(Clone, PartialEq, Props)]
struct OutdatedProps {
    crosses: bool,
    settings: bool,
}

#[component]
fn OutdatedFixture(props: OutdatedProps) -> impl IntoElement {
    use t3_client::types::EnvironmentId;
    use t3_ui::runtime::{
        Rt,
        host::{Choice, Started},
    };
    use t3_ui::state::nav::{Navigator, Route};
    t3_ui::theme::install(&Default::default());
    let store = ClientStore::default();
    let spawn_client = spawner();
    let server = FakeEnvironment::new("machine", spawn_client.clone());
    let from = if props.crosses {
        "1.0.0-nightly.20261101.1"
    } else {
        "1.0.0"
    };
    server.edit_descriptor(|descriptor| {
        descriptor["orchestrationProtocolVersion"] = json!(1);
        descriptor["serverVersion"] = json!(from);
        descriptor["capabilities"]["serverSelfUpdate"] = json!("boot-service");
    });
    server.register("server.updateServer", CallKind::Unary);
    let accepted = json!({"targetVersion":"1.1.0","method":"boot-service"});
    if props.settings {
        let reply = RefCell::new(Some(server.defer_reply("server.updateServer")));
        on_key("ctrl+shift+h", move |_| {
            if let Some(reply) = reply.borrow_mut().take() {
                reply.send(Ok(accepted.clone())).expect("update is waiting");
            }
        });
    } else {
        server.reply("server.updateServer", Ok(accepted));
    }
    let platform = server.platform();
    let clock = platform.fake.clone();
    let client = ClientRuntime::new(
        platform,
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawn_client.clone(),
    );
    let pairing = client.pair(server.pairing());
    spawn_client(
        async move {
            pairing.await.expect("saved for an update");
        }
        .boxed_local(),
    );
    let restarted = server.clone();
    on_key("ctrl+shift+r", move |_| {
        restarted.reset_descriptor();
        restarted.edit_descriptor(|descriptor| descriptor["serverVersion"] = json!("1.1.0"));
        restarted.edit_config(|config| config["environment"]["serverVersion"] = json!("1.1.0"));
    });
    on_key("ctrl+shift+a", move |_| clock.advance(2_000));
    let seen = signal(String::new());
    let stage = signal(String::new());
    if props.settings {
        use futures::StreamExt;
        use t3_client::services::updates::{ServerUpdateStage, ServerUpdateState};
        let state = client
            .server_updates()
            .state(EnvironmentId("machine".into()));
        let mut changes = state.observe(0);
        spawn(async move {
            while changes.next().await.is_some() {
                let current = match state.snapshot().value.as_deref() {
                    Some(ServerUpdateState::Running {
                        stage: ServerUpdateStage::Resuming,
                        ..
                    }) => "server is resuming",
                    Some(ServerUpdateState::Running { .. }) => "server is downloading",
                    _ => "",
                };
                stage.set(current.into());
            }
        });
    }
    let wire = server.clone();
    let reader = client.clone();
    on_key("ctrl+shift+i", move |_| {
        let required = reader.server_update_required(&EnvironmentId("machine".into()));
        seen.set(format!(
            "{} update calls, required {required}",
            wire.calls("server.updateServer").len()
        ));
    });
    Rt::boot(
        store,
        Started {
            backend: Rc::new(client.clone()),
            choice: Choice::Client,
            paired: true,
        },
    );
    use t3_ui::state::nav::SettingsPage;
    provide_context(Navigator::new(if props.settings {
        Route::Settings(SettingsPage::Connections)
    } else {
        Route::Pair
    }));
    let screen = if props.settings {
        provide_context(t3_ui::runtime::services::connection::actions_for_version(
            &client,
            Some("1.1.0"),
        ));
        t3_ui::screens::settings::shell::screen_for(SettingsPage::Connections, &client)
    } else {
        t3_ui::screens::connect::screen_for_version(Some(client), Some("1.1.0"))
    };
    toast_provider(
        view()
            .w_full()
            .h_full()
            .child(screen)
            .child(text(move || seen.get()))
            .child(text(move || stage.get())),
        Position::TopRight,
    )
}

fn outdated(crosses: bool, settings: bool) -> Headless {
    let mut config = EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        ..EngineConfig::new(Root::new::<OutdatedFixture>(move || OutdatedProps {
            crosses,
            settings,
        }))
    };
    config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    config.environment.os = nsh_core::platform::Os::Linux;
    Headless::start(config).expect("headless outdated server")
}

#[test]
fn an_outdated_server_updates_from_the_connect_screen() {
    let mut app = outdated(false, false);
    app.wait_for("role:button[Update]")
        .expect("pre-pair update offered");
    app.press_key("ctrl+shift+i").expect("inspect");
    app.wait_for("0 update calls, required true")
        .expect("nothing sent before the press");
    app.press("role:button[Update]").expect("update");
    app.wait_for("Restarting…").expect("handed to the server");
    app.press_key("ctrl+shift+r")
        .expect("server comes back compatible");
    app.press_key("ctrl+shift+a").expect("poll again");
    app.wait_for("Fake host server updated").expect("success");
    assert!(app.screen().shows("Reconnected on t3@1.1.0."));
    app.press_key("ctrl+shift+i").expect("inspect");
    app.wait_for("1 update calls, required false")
        .expect("one update, then connected");
}

#[test]
fn an_outdated_server_on_the_other_track_is_left_to_a_track_switch() {
    let mut app = outdated(true, false);
    app.wait_for("Switch tracks in About → Update track")
        .expect("track note");
    assert_eq!(app.screen().count("role:button[Update]"), Ok(0));
    app.press_key("ctrl+shift+i").expect("inspect");
    app.wait_for("0 update calls, required true")
        .expect("nothing sent");
}

#[test]
fn an_outdated_saved_server_updates_from_connection_settings() {
    let mut app = outdated(false, true);
    app.wait_for("text:/Client not supported$/")
        .expect("outdated saved server");
    let update = "role:button[Update]";
    app.wait_for(update)
        .expect("settings offers the same update");
    app.press_key("ctrl+shift+i")
        .expect("inspect before pressing Update");
    app.wait_for("0 update calls, required true")
        .expect("nothing sent before the press");
    app.press(update).expect("update the saved server");
    app.press_key("ctrl+shift+i")
        .expect("inspect after pressing Update");
    app.wait_for("1 update calls, required true")
        .expect("one request before the server returns");
    app.wait_for("server is downloading").expect("reply held");
    assert_eq!(app.screen().count(update), Ok(0));
    app.wait_for("Downloading…")
        .expect("download progress is visible");
    app.press_key("ctrl+shift+h").expect("accept the update");
    app.wait_for("server is resuming")
        .expect("handed to the server");
    assert_eq!(app.screen().count(update), Ok(0));
    app.wait_for("Restarting…")
        .expect("restart progress is visible");
    app.wait_for("text:/ · Restarting$/")
        .expect("the connection subtitle reflects the restart");
    app.press_key("ctrl+shift+r")
        .expect("server comes back compatible");
    app.press_key("ctrl+shift+a").expect("poll again");
    app.wait_for("Fake host server updated").expect("success");
    assert!(app.screen().shows("Reconnected on t3@1.1.0."));
    assert_eq!(app.screen().count(update), Ok(0));
    app.press_key("ctrl+shift+i").expect("inspect");
    app.wait_for("1 update calls, required false")
        .expect("one update, then connected");
}

#[test]
fn connection_settings_refuses_an_outdated_server_on_the_other_track() {
    let mut app = outdated(true, true);
    app.wait_for("Switch tracks in About → Update track")
        .expect("the same track refusal as Connect");
    assert_eq!(app.screen().count("role:button[Update]"), Ok(0));
    app.press_key("ctrl+shift+i").expect("inspect");
    app.wait_for("0 update calls, required true")
        .expect("nothing sent");
}

#[component]
fn LocalVersionFixture() -> impl IntoElement {
    use t3_client::types::EnvironmentId;
    use t3_ui::{
        runtime::{
            Rt,
            host::{Choice, Started},
        },
        state::nav::{Navigator, Route, SettingsPage},
    };

    t3_ui::theme::install(&Default::default());
    let spawn_client = spawner();
    let server = FakeEnvironment::new("machine", spawn_client.clone());
    managed_server(&server, "machine", "Local host", true);
    let stream = server.stream_results(MANAGED_UPDATE);
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        server.platform(),
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawn_client.clone(),
    );
    let pairing = client.pair(server.pairing());
    let local = client.clone();
    spawn_client(
        async move {
            pairing.await.expect("paired");
            local.supply_test_primary_route(&EnvironmentId("machine".into()));
        }
        .boxed_local(),
    );
    on_key("ctrl+shift+h", move |_| {
        stream
            .unbounded_send(Ok(json!({
                "type":"complete",
                "result":{"method":"boot-service","targetVersion":"1.1.0","updateId":"trial"}
            })))
            .expect("update is waiting");
    });
    Rt::boot(
        store,
        Started {
            backend: Rc::new(client.clone()),
            choice: Choice::Client,
            paired: true,
        },
    );
    provide_context(Navigator::new(Route::Settings(SettingsPage::Access)));
    provide_context(t3_ui::runtime::services::connection::actions_for_version(
        &client,
        Some("1.1.0"),
    ));
    toast_provider(
        t3_ui::screens::settings::shell::screen_for(SettingsPage::Access, &client),
        Position::TopRight,
    )
}

#[test]
fn the_local_version_row_keeps_progress_in_sharing_and_access() {
    let mut config = EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        ..EngineConfig::new(Root::of::<LocalVersionFixture>())
    };
    config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    config.environment.os = nsh_core::platform::Os::Linux;
    let mut app = Headless::start(config).expect("headless local server");
    app.wait_for("Local host")
        .expect("local environment selected");
    let update = "role:button[Update to 1.1.0]";
    app.wait_for("text:/^Version$/")
        .expect("the local Version row is visible");
    app.wait_for(update)
        .expect("version mismatch offers an update");
    app.press(update).expect("start the local update");
    app.wait_for("Downloading…")
        .expect("local download progress is visible");
    assert_eq!(app.screen().count(update), Ok(0));
    app.press_key("ctrl+shift+h").expect("accept the update");
    app.wait_for("Restarting…")
        .expect("local restart progress is visible");
    assert_eq!(app.screen().count(update), Ok(0));
}
