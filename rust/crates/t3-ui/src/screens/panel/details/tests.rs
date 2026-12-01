use super::*;

use nsh_core::platform::{Environment, Idiom, Os};
use nsh_engine::{EngineConfig, Root};
use nsh_testing::{Headless, WAIT};
use serde_json::{Value as Json, json};
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    testing::{
        CallKind,
        environment::{FakeEnvironment, NOW, projection, shell},
    },
    types::{EnvironmentId, ThreadId},
};
use t3_contracts::{
    orchestration_v2::OrchestrationV2CreationSource, preview::PreviewStopLocalServerInput,
};

use crate::{
    runtime::{
        Rt,
        host::Choice,
        services::{git_panel::thread_details_runtime, links::link_opener},
    },
    screens::panel::PanelStore,
    state::nav::Navigator,
    ui::toast::{Position, toast_provider},
};

const DISCOVER: &str = "subscribeDiscoveredLocalServers";
const STOP: &str = "preview.stopLocalServer";
const OPEN: &str = "preview.open";
const STOP_FIRST: &str = "role:button[Stop localhost:4100]";
const OPEN_FIRST: &str = "role:button[Open localhost:4100]";
const STOP_THIRD: &str = "role:button[Stop localhost:4102]";
const THREAD_STREAM: &str = "orchestration.subscribeThread";
/// A direct private route: servers open on this host from the client.
const TAILNET: &str = "https://workstation.example.ts.net";
const UNTOUCHED: &str = "Stopped [] · Preview [] · External []";
/// What a server could name in place of a local web address.
const UNSAFE: [&str; 7] = [
    "https://evil.example:4100/steal",
    "grokbot://app/v1/prompt?text=pwn",
    "vscode://file/C:/Users/me/a.rs:3",
    "file:///etc/passwd",
    "javascript:alert(1)",
    "http://192.168.1.5:4105/",
    "vscode://localhost/Users/me/a.rs",
];
/// Texts in the value colors the usage rows take, to compare theirs against.
const REFERENCE_TONES: [(&str, &str); 4] = [
    ("ref error", "text-error-foreground"),
    ("ref warning", "text-warning-foreground"),
    ("ref normal", "text-foreground/80"),
    ("ref muted", "text-muted-foreground"),
];
const REFUSED: &str = "Connection or selection changed. Review and try again.";
const UNCERTAIN: &str = "Connection lost. The change may not have applied.";

fn ports() -> Json {
    let mut servers = (4100..4109)
        .map(|port| {
            let terminal = if port == 4100 {
                json!({"threadId":"alpha","terminalId":"term"})
            } else {
                Json::Null
            };
            let agent = if port == 4100 {
                Json::Null
            } else {
                json!({"threadId":"alpha"})
            };
            let pid = (port != 4101).then_some(port + 10);
            json!({
                "host":"127.0.0.1", "port":port, "url":format!("http://127.0.0.1:{port}/"),
                "processName":"Vite", "pid":pid, "terminal":terminal, "agent":agent,
            })
        })
        .collect::<Vec<_>>();
    servers.push(json!({
        "host":"127.0.0.1", "port":4200, "url":"http://127.0.0.1:4200/",
        "processName":"Next.js", "pid":4300, "terminal":null, "agent":{"threadId":"beta"},
    }));
    servers.push(json!({
        "host":"127.0.0.1", "port":4400, "url":"http://127.0.0.1:4400/",
        "processName":null, "pid":null, "terminal":null,
    }));
    json!({"servers":servers,"scannedAt":NOW})
}

/// One row per unsafe address, then a local one, all Alpha's.
fn unsafe_ports() -> Json {
    let servers = UNSAFE
        .iter()
        .copied()
        .chain(["http://127.0.0.1:4107/"])
        .zip(4100..)
        .map(|(url, port)| {
            json!({
                "host":"127.0.0.1", "port":port, "url":url, "processName":"Vite",
                "pid":null, "terminal":null, "agent":{"threadId":"alpha"},
            })
        })
        .collect::<Vec<_>>();
    json!({"servers":servers,"scannedAt":NOW})
}

/// Windows two hours from their reset, so 60% of each has passed.
fn windows(rows: &[(&str, u32)]) -> Json {
    let now = crate::state::clock::now_ms().div_euclid(60_000) * 60_000;
    let reset = t3_client::time::iso_from_epoch_ms((now + 120 * 60_000) as u64);
    rows.iter()
        .map(|(label, used)| {
            json!({
                "id":label,"kind":"session","label":label,"usedPercent":used,
                "resetsAt":reset,"windowDurationMins":300,
            })
        })
        .collect()
}

fn provider(instance: &str, quota: Option<(&str, u32)>) -> Json {
    let mut provider = json!({
        "instanceId":instance, "driver":"codex", "enabled":true, "installed":true,
        "version":null, "status":"ready", "auth":{"status":"authenticated"},
        "checkedAt":NOW, "models":[], "skills":[], "slashCommands":[],
    });
    if let Some((label, used)) = quota {
        let now = crate::state::clock::now_ms().div_euclid(60_000) * 60_000;
        let reset = t3_client::time::iso_from_epoch_ms((now + 120 * 60_000) as u64);
        provider["usageLimits"] = json!({
            "checkedAt":NOW, "windows":[{
                "id":"session","kind":"session","label":label,"usedPercent":used,
                "resetsAt":reset,"windowDurationMins":300,
            }],
        });
    }
    provider
}

fn thread(id: &str, provider: &str, used: u64) -> Json {
    let mut thread = projection(id, id, json!([]), json!([]));
    thread["thread"]["providerInstanceId"] = json!(provider);
    thread["thread"]["modelSelection"]["instanceId"] = json!(provider);
    thread["providerTurns"] = json!([{
        "id":"t1", "providerThreadId":"pt", "nodeId":"root", "runAttemptId":null,
        "nativeTurnRef":null, "ordinal":1, "status":"completed", "startedAt":NOW,
        "completedAt":NOW, "tokenUsage":{
            "usedTokens":used, "maxTokens":200000, "autoCompactThreshold":160000, "updatedAt":NOW,
        },
    }]);
    thread
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    Ready,
    NoCapability,
    NoScope,
    LostStop,
    RejectedPreview,
    NoQuota,
    NoPreviewScope,
    UnsafeServers,
    PublicRoute,
    PublicRouteRejectedPreview,
    Tones,
    UnsupportedLimits,
    FailedLimits,
    NoWindows,
    NoMaxTokens,
}

#[derive(Clone, PartialEq, Props)]
struct FixtureProps {
    case: usize,
}

#[component]
fn DetailsFixture(props: FixtureProps) -> impl IntoElement {
    crate::theme::install(&Default::default());
    crate::state::clock::start();
    let owner = TaskOwner::here();
    let spawn: Spawner = Rc::new(move |future| owner.spawn(future));
    let environment = EnvironmentId("local".into());
    let alpha = ThreadKey {
        environment: environment.clone(),
        thread: ThreadId("alpha".into()),
    };
    let beta = ThreadKey {
        environment: environment.clone(),
        thread: ThreadId("beta".into()),
    };
    let is = |case: Case| props.case == case as usize;
    let public = is(Case::PublicRoute) || is(Case::PublicRouteRejectedPreview);
    let server = if public {
        FakeEnvironment::new("local", spawn.clone())
    } else {
        FakeEnvironment::at_origin("local", TAILNET, spawn.clone())
    };
    let mut scopes = vec!["orchestration:read", "orchestration:operate"];
    if !is(Case::NoPreviewScope) {
        scopes.push("preview:operate");
    }
    if props.case != Case::NoScope as usize {
        scopes.push("terminal:operate");
    }
    server.set_permissions(&scopes);
    server.set_shell(shell(&[("alpha", "Alpha"), ("beta", "Beta")]));
    let (alpha_used, beta_used) = if is(Case::Tones) {
        (170_000, 190_000)
    } else {
        (12_000, 92_000)
    };
    let mut alpha_thread = thread("alpha", "alpha-provider", alpha_used);
    if is(Case::NoMaxTokens) {
        alpha_thread["providerTurns"][0]["tokenUsage"]
            .as_object_mut()
            .expect("token usage")
            .remove("maxTokens");
    }
    server.set_thread("alpha", alpha_thread);
    server.set_thread("beta", thread("beta", "beta-provider", beta_used));
    server.edit_config(|config| {
        config["environment"]["capabilities"]["localServerStop"] =
            json!(props.case != Case::NoCapability as usize);
        config["settings"]["providerInstances"] = json!({
            "alpha-provider":{"driver":"codex","enabled":true},
            "beta-provider":{"driver":"codex","enabled":true},
        });
        config["providers"] = json!([
            provider(
                "alpha-provider",
                (props.case != Case::NoQuota as usize).then_some(("Alpha quota", 25))
            ),
            provider("beta-provider", Some(("Beta quota", 65))),
        ]);
        let limits = &mut config["providers"][0]["usageLimits"];
        if is(Case::Tones) {
            limits["windows"] = windows(&[
                ("Spent", 90),
                ("Nearly spent", 89),
                ("Low", 80),
                ("Not low", 79),
                ("Even", 60),
            ]);
        } else if is(Case::UnsupportedLimits) {
            limits["unavailable"] = json!({"reason":"unsupported"});
        } else if is(Case::FailedLimits) {
            limits["unavailable"] = json!({"reason":"probeFailed","message":"Token expired"});
        } else if is(Case::NoWindows) {
            limits["windows"] = json!([]);
        }
    });
    server.register(DISCOVER, CallKind::Stream);
    server.register(STOP, CallKind::Unary);
    server.register(OPEN, CallKind::Unary);
    for _ in 0..6 {
        let list = if is(Case::UnsafeServers) {
            unsafe_ports()
        } else {
            ports()
        };
        server.stream_snapshot(DISCOVER, vec![list]);
    }
    let stop_reply = (props.case == Case::LostStop as usize).then(|| server.defer_reply(STOP));
    if stop_reply.is_none() {
        server.reply(STOP, Ok(Json::Null));
    }
    if is(Case::RejectedPreview) || is(Case::PublicRouteRejectedPreview) {
        server.reply(
            OPEN,
            Err(json!({"_tag":"PreviewError","reason":"unavailable"})),
        );
    } else {
        server.reply(
            OPEN,
            Ok(json!({
                "threadId":"alpha","tabId":"dev","runtime":"server","updatedAt":NOW,
                "canGoBack":false,"canGoForward":false,
                "navStatus":{"_tag":"Success","url":"http://127.0.0.1:4100/","title":"Dev server"},
            })),
        );
    }

    let platform = server.platform();
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        platform.clone(),
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawn,
    );
    provide_context(Rt::new(store, Rc::new(client.clone()), Choice::Client));
    provide_context(Navigator::new(t3_client::navigation::Route::Thread(
        alpha.clone(),
    )));
    let host = PanelHost::new(PanelStore::default(), |_| {});
    let alpha_panel = host.panel(alpha.clone());
    provide_context(host);
    provide_context(link_opener(&client));

    let git_panel = client.git_panel();
    provide_context(thread_details_runtime(git_panel.clone()));
    let setup = client.clone();
    let pairing = server.pairing();
    owner.spawn(async move {
        git_panel
            .set_details_item("usage".into(), true)
            .await
            .expect("show usage");
        git_panel
            .set_details_item("context".into(), true)
            .await
            .expect("show context");
        setup.pair(pairing).await.expect("pair");
    });

    let selection = signal(false);
    on_key("f6", move |_| selection.update(|beta| *beta = !*beta));
    let height = signal(950.0);
    let natural_height = signal(0.0);
    on_key("f5", move |_| {
        let natural = natural_height.get_untracked();
        assert!(
            natural > 100.0 && natural < 800.0,
            "first page height {natural}"
        );
        height.set(natural + 24.0);
    });
    on_key("f7", move |_| {
        height.update(|height| *height = if *height > 150.0 { 142.0 } else { 950.0 })
    });
    for (key, item) in [("f2", "servers"), ("f3", "usage"), ("f4", "context")] {
        let settings = client.git_panel();
        on_key(key, move |_| {
            let settings = settings.clone();
            owner.spawn(async move {
                let visible = settings.details_visibility()[item];
                settings
                    .set_details_item(item.into(), !visible)
                    .await
                    .expect("toggle item");
            });
        });
    }

    let reading = signal(String::new());
    let inspecting = server.clone();
    on_key("f8", move |_| {
        let stop = inspecting.calls(STOP);
        let open = inspecting.calls(OPEN);
        let outside = platform.fake.opened_urls();
        reading.set(format!(
            "Stopped {} · Preview {} · External {}",
            Json::from(stop),
            Json::from(
                open.iter()
                    .map(|value| json!([value["threadId"], value["url"]]))
                    .collect::<Vec<_>>()
            ),
            json!(outside),
        ));
    });
    let held_thread = Rc::new(std::cell::RefCell::new(None));
    let holding = server.clone();
    let hold = held_thread.clone();
    on_key("ctrl+shift+h", move |_| {
        *hold.borrow_mut() = Some(holding.stream_updates(THREAD_STREAM));
    });
    on_key("ctrl+shift+g", move |_| {
        let held = held_thread.borrow();
        let updates = held.as_ref().expect("a held subscription");
        for frame in [
            json!({
                "kind":"snapshot","snapshotSequence":1,
                "projection":thread("beta", "beta-provider", 92_000),
            }),
            json!({"kind":"synchronized"}),
        ] {
            updates.unbounded_send(frame).expect("subscribed");
        }
    });
    let revoking = client.store().clone();
    let revoked = environment.clone();
    on_key("ctrl+shift+v", move |_| {
        let state = revoking.snapshot().environments[&revoked].clone();
        let mut config = (**state.config.as_ref().expect("config")).clone();
        config.environment.capabilities.local_server_stop = Some(false);
        assert!(revoking.set_config(&revoked, state.session, config));
    });
    let direct = client.browser_preview(alpha.clone());
    let refusals = signal(String::new());
    on_key("ctrl+shift+u", move |_| {
        let access = direct.thread_server_access().expect("session");
        let opens = UNSAFE.map(|url| direct.open_discovered_server(access.clone(), url.into()));
        let hidden = UNSAFE
            .iter()
            .filter(|url| direct.discovered_external_url(url).is_none())
            .count();
        let local = direct.discovered_external_url("http://127.0.0.1:4107/");
        owner.spawn(async move {
            let refused = futures::future::join_all(opens)
                .await
                .into_iter()
                .filter(|result| {
                    matches!(
                        result,
                        Err(t3_client::preview::browser::BrowserCommandError::InvalidUrl)
                    )
                })
                .count();
            refusals.set(format!(
                "Refused {refused} · no external {hidden} · local {local:?}"
            ));
        });
    });
    on_key("f9", move |_| {
        let _hold_reply = &stop_reply;
        server.disconnect_sockets();
    });
    let browser = client.browser_preview(alpha.clone());
    let binding = signal(None);
    let remember = browser.clone();
    on_key("f10", move |_| binding.set(remember.thread_server_access()));
    let replacement = signal(false);
    let mut changes = browser.changes();
    let watching = browser.clone();
    crate::runtime::tasks::watch(async move {
        while changes.next().await.is_some() {
            if let Some(old) = binding.get_untracked()
                && watching
                    .thread_server_access()
                    .is_some_and(|current| current != old)
            {
                replacement.set(true);
            }
        }
    });
    let reconnect = client.clone();
    on_key("ctrl+shift+r", move |_| {
        let action = reconnect.reconnect(&environment);
        owner.spawn(async move {
            action.await.expect("replace session");
        });
    });
    on_key("f12", move |_| {
        let access = binding
            .get_untracked()
            .expect("capture original server row");
        let stop = browser.stop_local_server(
            access,
            PreviewStopLocalServerInput {
                pid: 4110,
                port: 4100,
            },
        );
        owner.spawn(async move {
            servers::report_stop_result(stop.await);
        });
    });
    toast_provider(
        view()
            .child(text(move || reading.get()))
            .child(text(move || refusals.get()))
            .child(
                REFERENCE_TONES
                    .map(|(name, class)| text(name).app_class(tw(class)))
                    .into_iter()
                    .collect::<Vec<_>>(),
            )
            .child(text(move || {
                if replacement.get() {
                    "Replacement server session"
                } else {
                    ""
                }
            }))
            .child(text(move || {
                if alpha_panel.get().active().is_some() {
                    "Preview tab opened"
                } else {
                    ""
                }
            }))
            .child(dynamic(move || {
                let selected = if selection.get() {
                    beta.clone()
                } else {
                    alpha.clone()
                };
                let client = client.clone();
                untracked(|| {
                    client.open_thread(&selected);
                    let closing = selected.clone();
                    cleanup(move || client.close_thread(&closing));
                    view()
                        .on_layout(move |bounds: &Bounds<Points>| {
                            if height.get_untracked() == 950.0 {
                                natural_height.set(bounds.size.height.0);
                            }
                        })
                        .child(thread_details_panel(
                            selected,
                            Prop::bind(move || height.get()),
                            VersionControlSlots::default(),
                        ))
                })
            })),
        Position::TopRight,
    )
}

fn start(case: Case) -> Headless {
    let mut app = Headless::start(EngineConfig {
        viewport: size(px(800.0), px(1000.0)),
        environment: Environment {
            os: Os::Linux,
            idiom: Idiom::Desktop,
            ..Default::default()
        },
        ui_sets: crate::registries(),
        ..EngineConfig::new(Root::new::<DetailsFixture>(move || FixtureProps {
            case: case as usize,
        }))
    })
    .expect("mount thread details");
    app.wait_for("text:localhost:4100")
        .expect("discover Alpha's servers");
    app
}

#[test]
fn pages_four_rows_and_scopes_servers_quota_and_context_on_thread_switch() {
    let mut app = start(Case::Ready);
    app.wait_for("Alpha quota").expect("selected quota");
    app.wait_for("12k / 200k").expect("Alpha context");
    assert!(app.screen().shows("75%"));
    assert!(app.screen().shows("Terminal · Vite"));
    assert!(app.screen().shows("Agent · Vite"));
    assert!(app.screen().shows("localhost:4103"));
    for port in [4104, 4200, 4400] {
        assert!(!app.screen().shows(&format!("localhost:{port}")));
    }
    app.press("role:button[Show 4 more]")
        .expect("show next four");
    app.wait_for("text:localhost:4107").expect("eighth row");
    assert!(!app.screen().shows("localhost:4108"));
    app.press("role:button[Show 1 more]").expect("show ninth");
    app.wait_for("text:localhost:4108").expect("ninth row");
    app.press("role:button[Show less]")
        .expect("collapse servers");
    app.wait_for_gone("text:localhost:4104", WAIT)
        .expect("four rows");

    app.press_key("f6").expect("switch to Beta");
    app.wait_for("text:localhost:4200").expect("Beta server");
    app.wait_for("Beta quota").expect("Beta quota");
    app.wait_for("92k / 200k").expect("Beta context");
    assert!(app.screen().shows("35%"));
    for old in ["localhost:4100", "Alpha quota", "12k / 200k"] {
        assert!(!app.screen().shows(old));
    }
}

#[test]
fn visibility_toggles_and_compact_density_apply_independently() {
    let mut app = start(Case::Ready);
    for (key, text) in [
        ("f2", "text:localhost:4100"),
        ("f3", "Alpha quota"),
        ("f4", "12k / 200k"),
    ] {
        app.wait_for(text).expect("visible setting");
        app.press_key(key).expect("hide item");
        app.wait_for_gone(text, WAIT).expect("hidden item");
        app.press_key(key).expect("show item");
        app.wait_for(text).expect("item restored");
    }

    app.press_key("f7").expect("constrain card height");
    app.wait_for_gone("text:localhost:4100", WAIT)
        .expect("servers need full density");
    assert!(app.screen().shows("Alpha quota"));
    assert!(app.screen().shows("12k / 200k"));
    app.press_key("f7").expect("restore full height");
    app.wait_for("text:localhost:4100")
        .expect("servers restored");
}

#[test]
fn expanded_server_rows_scroll_without_hiding_the_section() {
    let mut app = start(Case::Ready);
    app.wait_for("Alpha quota").expect("selected quota");
    app.wait_for("12k / 200k").expect("context");
    app.press_key("f5")
        .expect("leave enough room for the first page");
    app.press("role:button[Show 4 more]")
        .expect("expand servers");
    app.wait_for("text:localhost:4104")
        .expect("servers remain at full density");
    app.scroll("id:thread-details-scroll", px(160.0))
        .expect("scroll to overflow rows");
    app.wait_for("text:localhost:4107")
        .expect("see the eighth server");
}

#[test]
fn displays_a_pace_marker_reset_tooltip_and_the_compaction_threshold() {
    let mut app = start(Case::Ready);
    app.wait_for("Alpha quota").expect("quota loaded");
    assert!(
        app.screen()
            .matches("id:thread-usage-pace")
            .expect("valid selector")
    );
    assert!(
        app.screen()
            .matches("id:thread-context-compaction")
            .expect("valid selector")
    );
    app.hover("Alpha quota").expect("hover quota");
    app.wait_for("text:/^Resets in/").expect("reset tooltip");
    app.wait_for("Under pace").expect("pace tooltip");
    app.hover("12k / 200k").expect("hover context");
    app.wait_for("Compacts automatically at about 160,000 tokens.")
        .expect("threshold tooltip");
}

#[test]
fn provider_without_limits_does_not_borrow_another_instances_quota() {
    let mut app = start(Case::NoQuota);
    app.wait_for("12k / 200k").expect("thread loaded");
    assert!(!app.screen().shows("Beta quota"));
    assert!(
        !app.screen()
            .matches("id:thread-usage-pace")
            .expect("valid selector")
    );
}

#[test]
fn server_stop_requires_capability_scope_and_pid() {
    for case in [Case::NoCapability, Case::NoScope] {
        let app = start(case);
        assert!(!app.screen().matches(STOP_FIRST).expect("valid selector"));
    }
    let mut app = start(Case::Ready);
    assert!(
        !app.screen()
            .matches("role:button[Stop localhost:4101]")
            .expect("valid selector")
    );
    app.press(STOP_FIRST).expect("stop matching server");
    app.press_key("f8").expect("inspect write");
    app.wait_for(r#"Stopped [{"pid":4110,"port":4100}] · Preview [] · External []"#)
        .expect("stop reached server");
}

#[test]
fn stale_server_stop_is_refused_before_any_send() {
    let mut app = start(Case::Ready);
    app.press_key("f10").expect("capture first session");
    app.press_key("ctrl+shift+r").expect("replace session");
    app.wait_for("Replacement server session")
        .expect("old session replaced");
    app.wait_for("text:localhost:4100")
        .expect("replacement row");
    app.press_key("f12").expect("use old control");
    app.wait_for(REFUSED).expect("explain stale session");
    app.press_key("f8").expect("inspect write");
    app.wait_for("Stopped [] · Preview [] · External []")
        .expect("no stale RPC");
}

#[test]
fn stop_lost_reply_reports_uncertainty_without_replaying() {
    let mut app = start(Case::LostStop);
    app.press(STOP_FIRST).expect("stop server");
    app.press_key("f8").expect("inspect write");
    app.wait_for(r#"Stopped [{"pid":4110,"port":4100}] · Preview [] · External []"#)
        .expect("stop sent");
    app.press_key("f9").expect("close socket before the reply");
    app.wait_for(UNCERTAIN).expect("delivery warning");
    app.press_key("f8").expect("inspect after close");
    app.wait_for(r#"Stopped [{"pid":4110,"port":4100}] · Preview [] · External []"#)
        .expect("only one stop");
}

#[test]
fn opens_in_preview_and_modified_presses_open_only_the_system_browser() {
    let mut app = start(Case::Ready);
    app.press(OPEN_FIRST).expect("open preview");
    app.wait_for("Preview tab opened")
        .expect("mount tab in the same thread");
    app.press_key("f8").expect("inspect preview input");
    app.wait_for(r#"Stopped [] · Preview [["alpha","http://127.0.0.1:4100/"]] · External []"#)
        .expect("thread preview receives server URL");

    for modifier in ["ctrl", "cmd"] {
        let mut app = start(Case::Ready);
        app.hold_keys(modifier, true).expect("hold modifier");
        app.press(OPEN_FIRST).expect("open system browser");
        app.hold_keys(modifier, false).expect("release modifier");
        app.press_key("f8").expect("inspect open");
        app.wait_for(
            r#"Stopped [] · Preview [] · External ["http://workstation.example.ts.net:4100/"]"#,
        )
        .expect("modified press bypasses preview");
    }
}

#[test]
fn a_failed_preview_open_falls_back_to_the_system_browser() {
    let mut app = start(Case::RejectedPreview);
    app.press(OPEN_FIRST).expect("try preview");
    app.press_key("f8").expect("inspect fallback");
    app.wait_for(
        r#"Stopped [] · Preview [["alpha","http://127.0.0.1:4100/"]] · External ["http://workstation.example.ts.net:4100/"]"#,
    )
    .expect("the server's address on the direct route opened externally");
    assert!(!app.screen().shows("Preview tab opened"));
}

/// Presses `row` plainly, then with the system-browser modifier. A disabled row may refuse the
/// press itself; either way the caller checks that nothing opened.
fn press_both_ways(app: &mut Headless, row: &str) {
    let _ = app.press(row);
    app.hold_keys("ctrl", true).expect("hold modifier");
    let _ = app.press(row);
    app.hold_keys("ctrl", false).expect("release modifier");
}

#[test]
fn a_server_naming_anything_but_a_local_web_address_opens_nothing() {
    let mut app = start(Case::UnsafeServers);
    app.press("role:button[Show 4 more]").expect("every row");
    app.wait_for("text:localhost:4107").expect("local row");
    for port in 4100..4107 {
        let row = format!("role:button[Open localhost:{port}]");
        assert!(!app.screen().enabled(&row).expect("one row"), "{port}");
        press_both_ways(&mut app, &row);
    }
    app.press_key("f8").expect("inspect");
    app.wait_for(UNTOUCHED).expect("nothing opened");
    assert!(
        app.screen()
            .enabled("role:button[Open localhost:4107]")
            .expect("one row")
    );

    // The client refuses the same addresses from any caller.
    app.press_key("ctrl+shift+u").expect("ask the client");
    app.wait_for(
        r#"Refused 7 · no external 7 · local Some("http://workstation.example.ts.net:4107/")"#,
    )
    .expect("refused before any send");
    app.press_key("f8").expect("inspect");
    app.wait_for(UNTOUCHED).expect("nothing sent");
}

#[test]
fn without_a_direct_route_only_the_preview_can_open_a_server() {
    let mut app = start(Case::PublicRoute);
    app.hold_keys("ctrl", true).expect("hold modifier");
    app.press(OPEN_FIRST).expect("ask for the system browser");
    app.hold_keys("ctrl", false).expect("release modifier");
    app.wait_for("Unable to open in browser")
        .expect("explain the refusal");
    app.press_key("f8").expect("inspect");
    app.wait_for(UNTOUCHED).expect("nothing opened");
    app.press(OPEN_FIRST).expect("open preview");
    app.wait_for("Preview tab opened")
        .expect("the server's browser reaches its own loopback");
    app.press_key("f8").expect("inspect");
    app.wait_for(r#"Stopped [] · Preview [["alpha","http://127.0.0.1:4100/"]] · External []"#)
        .expect("preview only");

    let mut app = start(Case::PublicRouteRejectedPreview);
    app.press(OPEN_FIRST).expect("try preview");
    app.wait_for("Unable to open preview")
        .expect("report the failure with no address to fall back to");
    app.press_key("f8").expect("inspect");
    app.wait_for(r#"Stopped [] · Preview [["alpha","http://127.0.0.1:4100/"]] · External []"#)
        .expect("no fallback");
}

#[test]
fn rows_are_disabled_without_preview_permission() {
    let mut app = start(Case::NoPreviewScope);
    assert!(!app.screen().enabled(OPEN_FIRST).expect("one row"));
    press_both_ways(&mut app, OPEN_FIRST);
    app.press_key("f8").expect("inspect");
    app.wait_for(UNTOUCHED).expect("nothing opened");
}

#[test]
fn one_stop_runs_at_a_time() {
    let mut app = start(Case::LostStop);
    assert!(app.screen().enabled(STOP_THIRD).expect("one control"));
    app.press(STOP_FIRST).expect("stop server");
    for control in [STOP_FIRST, STOP_THIRD] {
        assert!(!app.screen().enabled(control).expect("one control"));
        let _ = app.press(control);
    }
    app.press_key("f8").expect("inspect writes");
    app.wait_for(r#"Stopped [{"pid":4110,"port":4100}] · Preview [] · External []"#)
        .expect("one stop in flight");
}

#[test]
fn a_stop_capability_revoked_in_place_refuses_an_earlier_control() {
    let mut app = start(Case::Ready);
    app.press_key("f10").expect("capture the row's access");
    app.press_key("ctrl+shift+v")
        .expect("revoke the capability");
    app.wait_for_gone(STOP_FIRST, WAIT)
        .expect("the session applied the change");
    app.press_key("f12").expect("use the earlier control");
    app.wait_for(REFUSED).expect("explain the refusal");
    app.press_key("f8").expect("inspect write");
    app.wait_for(UNTOUCHED).expect("no revoked RPC");
}

#[test]
fn hiding_servers_returns_the_list_to_its_first_page() {
    let mut app = start(Case::Ready);
    app.press("role:button[Show 4 more]").expect("expand");
    app.wait_for("text:localhost:4107").expect("eighth row");
    app.press_key("f2").expect("hide servers");
    app.wait_for_gone("text:localhost:4100", WAIT)
        .expect("hidden");
    app.press_key("f2").expect("show servers");
    app.wait_for("text:localhost:4100").expect("shown again");
    assert!(!app.screen().shows("localhost:4104"));
    assert!(
        app.screen()
            .matches("role:button[Show 4 more]")
            .expect("valid selector")
    );
}

#[test]
fn a_thread_still_loading_shows_no_borrowed_quota() {
    let mut app = start(Case::Ready);
    app.wait_for("Alpha quota").expect("selected quota");
    app.press_key("ctrl+shift+h")
        .expect("hold Beta's projection");
    app.press_key("f6").expect("switch to Beta");
    app.wait_for("text:localhost:4200").expect("Beta's card");
    for quota in ["Alpha quota", "Beta quota"] {
        assert!(!app.screen().shows(quota), "{quota}");
    }
    app.press_key("ctrl+shift+g").expect("deliver Beta");
    app.wait_for("Beta quota").expect("Beta's own quota");
    assert!(!app.screen().shows("Alpha quota"));
}

#[test]
fn rows_take_the_warning_and_error_tones_and_name_their_pace() {
    let mut app = start(Case::Tones);
    app.wait_for("Even").expect("quota loaded");
    app.wait_for("170k / 200k").expect("context loaded");
    let color = |app: &Headless, text: &str| {
        app.screen()
            .span_style(&format!("text:{text}"))
            .expect("one text")
            .color
    };
    let error = color(&app, "ref error");
    let warning = color(&app, "ref warning");
    let normal = color(&app, "ref normal");
    assert!(error != warning && warning != normal && error != normal);
    for (value, tone) in [
        ("10%", &error),
        ("11%", &warning),
        ("20%", &warning),
        ("21%", &normal),
        ("40%", &normal),
        ("170k / 200k", &warning),
    ] {
        assert_eq!(&color(&app, value), tone, "{value}");
    }
    app.hover("label:Spent: 10% left").expect("hover");
    app.wait_for("Ahead of pace").expect("used faster");
    app.hover("label:Even: 40% left").expect("hover");
    app.wait_for("On pace").expect("on pace");

    app.press_key("f6").expect("switch to Beta");
    app.wait_for("190k / 200k").expect("Beta context");
    assert_eq!(color(&app, "190k / 200k"), error);
}

#[test]
fn unavailable_limits_name_the_row_and_keep_the_reason_in_the_tooltip() {
    for (case, reason) in [
        (
            Case::UnsupportedLimits,
            "This account has no subscription limits.",
        ),
        (Case::FailedLimits, "Token expired"),
        (Case::NoWindows, "No limits reported."),
    ] {
        let mut app = start(case);
        app.wait_for("label:Limits: Unavailable").expect("row name");
        assert!(app.screen().shows("Limits"));
        assert!(app.screen().shows("Unavailable"));
        assert!(!app.screen().shows(reason));
        assert!(!app.screen().shows("Alpha quota"));
        app.hover("label:Limits: Unavailable").expect("hover");
        app.wait_for(reason).expect("reason");
    }
}

#[test]
fn context_without_a_window_size_reads_tokens_used() {
    let mut app = start(Case::NoMaxTokens);
    app.wait_for("label:Context: 12k tokens used")
        .expect("row name");
    let style = |text: &str| {
        app.screen()
            .span_style(&format!("text:{text}"))
            .expect("one text")
            .color
    };
    // The muted value is the row without a bar.
    assert_eq!(style("12k"), style("ref muted"));
    assert!(
        !app.screen()
            .matches("id:thread-context-compaction")
            .expect("valid selector")
    );
    app.hover("label:Context: 12k tokens used").expect("hover");
    app.wait_for("Compacts automatically at about 160,000 tokens.")
        .expect("threshold");
    assert!(!app.screen().shows("12,000 of 200,000 tokens"));
}
