//! S13 through App's mounted toast host, with scripted RPC sockets, storage and a manual clock.

#![cfg(not(target_arch = "wasm32"))]

use std::{
    rc::Rc,
    time::{Duration, SystemTime},
};

use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::{Headless, LayoutNode};
use serde_json::json;
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    platform::{HostReply, PlatformEvent, Storage, StorageArea, StorageKey, StorageWrite},
    rpc::RpcEndpoint,
    testing::{
        CallKind,
        environment::{self, EnvironmentPlatform, FakeEnvironment},
    },
    thread_views::composer::{
        delivery_policy::ThreadSettings,
        send::{FanoutTarget, SendOptions},
    },
    types::{EnvironmentId, ThreadKey},
};
use t3_contracts::{
    orchestration_v2::OrchestrationV2CreationSource,
    provider_policy::{ProviderInteractionMode, RuntimeMode},
    rpc::{
        Empty, WsOrchestrationV2DispatchCommandRpc, WsServerProbeRpc, WsServerRefreshProvidersRpc,
    },
};
use t3_ui::{
    app::{app_tree, provide_client_services},
    runtime::{
        Rt,
        host::Choice,
        tasks::{TaskOwner, watch},
    },
    state::nav::Route,
    ui::toast::{ThreadToastData, ToastOptions, toast_manager},
};

const PROBE: &str = "server.probe";
const REFRESH: &str = "server.refreshProviders";
const STARRED: &str = "sourceControl.starred";
const STAR: &str = "sourceControl.star";
const LAUNCH: &str = "orchestration.launchThread";
const PROMPT: &str = "Enjoying T3 Code?";
const SLOW: &str = "Some requests are slow";
const NS: &str = "t3code:github-star-prompt";

#[derive(Clone, Copy, PartialEq)]
enum Forge {
    Missing,
    AlreadyStarred,
    StarSucceeds,
    StarFails,
}

#[derive(Clone, Copy, PartialEq, Props)]
struct FixtureProps {
    starred: Option<bool>,
    star_succeeds: bool,
    saved_dismissal: bool,
    timeline: bool,
    mobile_check: bool,
    fanout: bool,
}

type Client = ClientRuntime<EnvironmentPlatform>;

fn control(label: &'static str, run: impl Fn() + 'static) -> impl IntoElement {
    nsh_base::button()
        .accessibility_label(Some(label.into()))
        .on_press(run)
        .child(text(label.to_owned()))
}

fn send(
    owner: TaskOwner,
    client: Client,
    environment: &'static str,
    count: u64,
    command: &'static str,
    complete: Signal<u64>,
) {
    owner.spawn(async move {
        let session = client
            .client(&EnvironmentId(environment.into()))
            .and_then(|client| client.session())
            .expect("paired session");
        for id in 0..count {
            let input = serde_json::from_value(json!({
                "type": "message.dispatch",
                "commandId": format!("{command}-{id}"),
                "threadId": "thread",
                "messageId": format!("{command}-{id}"),
                "createdBy": "user",
                "creationSource": "web",
                "text": "A prompt",
                "attachments": [],
                "dispatchMode": {"type": "start_immediately"}
            }))
            .expect("message command");
            session
                .call::<WsOrchestrationV2DispatchCommandRpc>(input)
                .await
                .expect("acknowledged send");
            complete.update(|value| *value += 1);
        }
    });
}

#[component]
fn Fixture(props: FixtureProps) -> impl IntoElement {
    let owner = TaskOwner::here();
    let app_owner = Owner::current();
    let spawner: Spawner = Rc::new(move |task| {
        app_owner.run(|| {
            watch(task);
        })
    });
    let primary = FakeEnvironment::new("primary", spawner.clone());
    let secondary = FakeEnvironment::at_origin("secondary", "https://second.test", spawner.clone());
    primary.set_permissions(&["orchestration:read", "orchestration:operate"]);
    secondary.set_permissions(&[
        "orchestration:read",
        "orchestration:operate",
        "source-control:write",
    ]);
    // A different answer on the first environment makes it observable which account was checked.
    primary.register(STARRED, CallKind::Unary);
    primary.reply(STARRED, Ok(json!(true)));
    let mut held_check = None;
    if let Some(starred) = props.starred {
        secondary.register(STARRED, CallKind::Unary);
        if props.mobile_check {
            held_check = Some(secondary.defer_reply(STARRED));
        } else {
            secondary.reply(STARRED, Ok(json!(starred)));
        }
        secondary.register(STAR, CallKind::Unary);
        secondary.reply(STAR, Ok(json!(props.star_succeeds)));
    }
    primary.set_label("Primary machine");
    secondary.set_label("Second machine");
    secondary.register(REFRESH, CallKind::Unary);
    let fanout_replies = if props.fanout {
        primary.register(LAUNCH, CallKind::Unary);
        (0..2).map(|_| primary.defer_reply(LAUNCH)).collect()
    } else {
        Vec::new()
    };

    if props.timeline || props.fanout {
        primary.set_shell(environment::shell(&[("thread", "Star activity thread")]));
    }
    let route = if props.timeline {
        let at = environment::NOW;
        let items = (0..50).map(|index| {
            let id = format!("item-{index}");
            let item = json!({
                "type": "user_message", "id": id, "threadId": "thread",
                "runId": "run", "nodeId": null, "providerThreadId": "pt",
                "providerTurnId": null, "nativeItemRef": null, "parentItemId": null,
                "ordinal": index, "status": "completed", "title": null,
                "startedAt": at, "completedAt": at, "updatedAt": at,
                "messageId": format!("message-{index}"), "text": format!("Timeline message {index}"),
                "inputIntent": "turn_start", "attachments": [], "createdBy": "user",
                "creationSource": "web",
            });
            json!({
                "position": index, "visibility": "local", "sourceThreadId": "thread",
                "sourceItemId": id, "item": item,
            })
        }).collect::<Vec<_>>();
        let mut projection =
            environment::projection("thread", "Star activity thread", json!([]), json!([]));
        projection["visibleTurnItems"] = json!(items);
        projection["messages"] = json!((0..50).map(|index| json!({
            "id": format!("message-{index}"), "threadId": "thread", "runId": "run",
            "nodeId": null, "role": "user", "text": format!("Timeline message {index}"),
            "attachments": [], "streaming": false, "createdBy": "user", "creationSource": "web",
            "createdAt": at, "updatedAt": at,
        })).collect::<Vec<_>>());
        primary.set_thread("thread", projection);
        Route::Thread(ThreadKey {
            environment: "primary".into(),
            thread: "thread".into(),
        })
    } else {
        Route::Home
    };
    let platform = primary.platform().with_environment(&secondary);
    let clock = platform.fake.clone();
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        platform.clone(),
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawner,
    );

    let ready = signal(false);
    let paired = client.clone();
    let a = primary.pairing();
    let b = secondary.pairing();
    let persisted = platform.clone();
    let restart = props.saved_dismissal;
    watch(async move {
        if restart {
            persisted
                .write(
                    StorageArea::Ordinary,
                    vec![
                        StorageWrite {
                            key: StorageKey::new(NS, None, "sent"),
                            value: Some(b"6".to_vec()),
                        },
                        StorageWrite {
                            key: StorageKey::new(NS, None, "dismissed"),
                            value: Some(b"true".to_vec()),
                        },
                    ],
                )
                .await
                .expect("restore star prompt preferences");
        }
        let a = paired.pair(a).await.expect("pair primary");
        let b = paired.pair(b).await.expect("pair secondary");
        for environment in [a, b] {
            paired
                .client(&environment)
                .expect("saved environment")
                .ready()
                .await
                .expect("live session");
        }
        ready.set(true);
    });

    let complete = signal(0_u64);
    let first = client.clone();
    let sixth = client.clone();
    let after_restart = client.clone();
    let short_call = client.clone();
    let long_call = client.clone();
    let short_reply = stored(None);
    let long_reply = stored(None);
    let held_check = stored(held_check);
    let fanout_replies = stored(fanout_replies.into_iter().map(Some).collect::<Vec<_>>());
    let fanout_client = client.clone();
    let fanout_server = primary.clone();
    let stored_result = signal(String::new());
    let storage_writes = signal(0_u64);
    let set_dismissed = platform.clone();
    let snapshot = {
        let platform = platform.clone();
        let primary = primary.clone();
        let secondary = secondary.clone();
        move || {
            let platform = platform.clone();
            let primary = primary.clone();
            let secondary = secondary.clone();
            owner.spawn(async move {
                let read = |record| platform.get(StorageArea::Ordinary, StorageKey::new(NS, None, record));
                let sent = read("sent").await.expect("read count");
                let dismissed = read("dismissed").await.expect("read dismissal");
                let decode = |value: Option<Vec<u8>>| {
                    value.map(|bytes| String::from_utf8(bytes).expect("storage JSON"))
                        .unwrap_or_else(|| "unset".into())
                };
                let opened = platform.fake.opened_urls();
                let opened = if opened.is_empty() { "none".to_owned() } else { opened.join(", ") };
                storage_writes.set(platform.fake.storage_write_count());
                stored_result.set(format!(
                    "Count {}, dismissed {}, primary checks {}, secondary checks {}, stars {}, opened {}",
                    decode(sent), decode(dismissed), primary.calls(STARRED).len(),
                    secondary.calls(STARRED).len(), secondary.calls(STAR).len(),
                    opened,
                ));
            });
        }
    };
    let short_server = primary.clone();
    let long_server = secondary.clone();
    let short_done = signal(false);
    let long_done = signal(false);
    let clock_14999 = clock.clone();
    let clock_1 = clock.clone();
    let clock_29999 = clock.clone();
    let clock_104999 = clock.clone();
    let suspend = clock.clone();
    let resume = clock.clone();
    view()
        .w_full()
        .h_full()
        .child(when(
            move || ready.get(),
            || text("Paired test environments".to_owned()),
        ))
        .child(text(move || format!("Accepted sends {}", complete.get())))
        .child(text(move || stored_result.get()))
        .child(text(move || {
            format!("Storage writes: {}", storage_writes.get())
        }))
        .child(when(
            move || short_done.get(),
            || text("Short RPC settled".to_owned()),
        ))
        .child(when(
            move || long_done.get(),
            || text("Long RPC settled".to_owned()),
        ))
        .child(
            view()
                .flex_row()
                .gap(px(4.0))
                .child(control("Send five", move || {
                    send(owner, first.clone(), "primary", 5, "first", complete)
                }))
                .child(control("Send sixth", move || {
                    send(owner, sixth.clone(), "secondary", 1, "sixth", complete)
                }))
                .child(control("Send again", move || {
                    send(
                        owner,
                        after_restart.clone(),
                        "secondary",
                        1,
                        "again",
                        complete,
                    )
                }))
                .child(control("Inspect storage", snapshot))
                .child(control("Raise other notice", || {
                    toast_manager().add(ToastOptions {
                        title: "Other notice".into(),
                        timeout: None,
                        data: ThreadToastData {
                            expandable_content: Some(Rc::new(|| {
                                nsh_base::input()
                                    .test_id("other-notice-input")
                                    .label(SharedString::from("Other notice details"))
                                    .w(px(140.0))
                                    .h(px(28.0))
                                    .into_element()
                            })),
                            ..Default::default()
                        },
                        ..Default::default()
                    });
                }))
                .child(control("Dismiss from another window", move || {
                    let platform = set_dismissed.clone();
                    owner.spawn(async move {
                        platform
                            .write(
                                StorageArea::Ordinary,
                                vec![StorageWrite {
                                    key: StorageKey::new(NS, None, "dismissed"),
                                    value: Some(b"true".to_vec()),
                                }],
                            )
                            .await
                            .expect("write dismissal");
                    });
                })),
        )
        .child(
            view()
                .flex_row()
                .gap(px(4.0))
                .child(control("14999 ms", move || clock_14999.advance(14_999)))
                .child(control("1 ms", move || clock_1.advance(1)))
                .child(control("29999 ms", move || clock_29999.advance(29_999)))
                .child(control("104999 ms", move || clock_104999.advance(104_999)))
                .child(control("Suspend", move || {
                    suspend.emit(PlatformEvent::Suspended)
                }))
                .child(control("Resume", move || {
                    resume.emit(PlatformEvent::Foreground)
                })),
        )
        .child(props.mobile_check.then(|| {
            control("Finish star check", move || {
                held_check
                    .with(Option::take)
                    .expect("deferred forge check")
                    .send(Ok(json!(false)))
                    .expect("forge check has a receiver");
            })
        }))
        .child(props.fanout.then(|| {
            view()
                .flex_row()
                .child(control("Send fanout", move || {
                    let service = fanout_client
                        .messages(&"primary".into())
                        .expect("send service");
                    owner.spawn(async move {
                        let model = |name: &str| {
                            serde_json::from_value(json!({"instanceId":"codex","model":name}))
                                .expect("model selection")
                        };
                        let sends = service.submit_multiple(
                            ["gpt-5.4", "gpt-5.2"].map(|name| FanoutTarget {
                                model: model(name),
                                text: "One prompt for both models".into(),
                            }).to_vec(),
                            SendOptions {
                                settings: Some(ThreadSettings {
                                    model_selection: model("gpt-5.4"),
                                    runtime_mode: RuntimeMode::FullAccess,
                                    interaction_mode: ProviderInteractionMode::Default,
                                }),
                                creation: Some(serde_json::from_value(json!({
                                    "projectId":"project","projectCwd":"/workspace/project",
                                    "workspaceMode":"worktree","branch":"main","worktreePath":null
                                })).expect("worktree options")),
                                ..Default::default()
                            },
                        ).await.expect("submit fanout");
                        assert!(sends.iter().all(|send| send.message.is_ok()));
                    });
                }))
                .children((0..2).map(move |index| {
                    let server = fanout_server.clone();
                    let label = ["Ack first launch", "Ack second launch"][index];
                    control(label, move || {
                        let calls = server.calls(LAUNCH);
                        let thread = calls[index]["threadId"].as_str().expect("launch thread id");
                        fanout_replies
                            .with(|replies| replies[index].take())
                            .expect("scripted launch")
                            .send(Ok(json!({
                                "threadId": thread, "resumed": false, "sequence": index + 2,
                                "projection": environment::projection(
                                    thread, "Fanout model thread", json!([]), json!([])
                                ),
                            })))
                            .expect("launch reply is waiting");
                    })
                }))
        }))
        .child(
            view()
                .flex_row()
                .gap(px(4.0))
                .child(control("Start short RPC", move || {
                    short_done.set(false);
                    short_reply.replace(Some(short_server.defer_reply(PROBE)));
                    let session = short_call
                        .client(&"primary".into())
                        .and_then(|client| client.session())
                        .expect("primary session");
                    owner.spawn(async move {
                        session
                            .call::<WsServerProbeRpc>(Empty {})
                            .await
                            .expect("probe");
                        short_done.set(true);
                    });
                }))
                .child(control("Start long RPC", move || {
                    long_done.set(false);
                    long_reply.replace(Some(long_server.defer_reply(REFRESH)));
                    let session = long_call
                        .client(&"secondary".into())
                        .and_then(|client| client.session())
                        .expect("secondary session");
                    let payload = serde_json::from_value(json!({})).expect("refresh payload");
                    owner.spawn(async move {
                        // A typed failure also settles the observation.
                        let _ = session.call::<WsServerRefreshProvidersRpc>(payload).await;
                        long_done.set(true);
                    });
                }))
                .child(control("Finish short RPC", move || {
                    short_reply
                        .with(Option::take)
                        .expect("short reply")
                        .send(Ok(json!({})))
                        .expect("short request is waiting");
                }))
                .child(control("Finish long RPC", move || {
                    long_reply
                        .with(Option::take)
                        .expect("long reply")
                        .send(Err(json!({"message": "refused"})))
                        .expect("long request is waiting");
                }))
                .child(control("Allow fake link open", move || {
                    clock.push_host(Ok(HostReply::Unit))
                })),
        )
        .child({
            let runtime = Rt::new(store, Rc::new(client.clone()), Choice::Client);
            app_tree(runtime, route, move || provide_client_services(&client))
        })
}

fn start(forge: Forge) -> Headless {
    start_with_dismissal(forge, false)
}

fn start_with_dismissal(forge: Forge, saved_dismissal: bool) -> Headless {
    start_fixture(forge, saved_dismissal, false, false, false)
}

fn start_fixture(
    forge: Forge,
    saved_dismissal: bool,
    timeline: bool,
    mobile_check: bool,
    fanout: bool,
) -> Headless {
    let mut fixture = Registry::new();
    fixture.register::<Fixture>();
    let mut sets = t3_ui::registries();
    sets.push(fixture);
    let mut config = EngineConfig {
        ui_sets: sets,
        viewport: size(px(1250.0), px(850.0)),
        clock: nsh_core::time::Clock::manual(SystemTime::UNIX_EPOCH),
        ..EngineConfig::new(Root::new::<Fixture>(move || FixtureProps {
            starred: (forge != Forge::Missing).then_some(forge == Forge::AlreadyStarred),
            star_succeeds: forge == Forge::StarSucceeds,
            saved_dismissal,
            timeline,
            mobile_check,
            fanout,
        }))
    };
    (config.environment.os, config.environment.idiom) = if mobile_check {
        (
            nsh_core::platform::Os::Android,
            nsh_core::platform::Idiom::Phone,
        )
    } else {
        (
            nsh_core::platform::Os::Linux,
            nsh_core::platform::Idiom::Desktop,
        )
    };
    let mut app = Headless::start(config).expect("headless app");
    app.wait_for("Paired test environments")
        .expect("fixture pairs");
    app
}

fn press(app: &mut Headless, button: &str) {
    app.press(&format!("role:button[{button}]")).expect(button);
    app.settle();
}

fn sixth_send(app: &mut Headless) {
    press(app, "Send five");
    app.wait_for("Accepted sends 5")
        .expect("first five settled");
    press(app, "Inspect storage");
    app.wait_for(
        "Count 5, dismissed unset, primary checks 0, secondary checks 0, stars 0, opened none",
    )
    .expect("five sends across the launch do not query forge");
    assert!(!app.screen().shows(PROMPT));
    press(app, "Send sixth");
    app.wait_for("Accepted sends 6").expect("sixth settled");
}

fn idle(app: &mut Headless) {
    press(app, "29999 ms");
    assert!(!app.screen().shows(PROMPT));
    press(app, "1 ms");
}

fn gone(app: &mut Headless, message: &str) {
    app.fast_forward(Duration::from_millis(600))
        .expect("exit transition");
    assert!(!app.screen().shows(message), "{message} stayed on screen");
}

fn prompt_view(app: &mut Headless) {
    sixth_send(app);
    idle(app);
    app.wait_for(PROMPT).expect("idle star prompt");
}

fn assert_dismissed(app: &mut Headless) {
    gone(app, PROMPT);
    press(app, "Inspect storage");
    app.wait_for(
        "Count 6, dismissed true, primary checks 0, secondary checks 1, stars 0, opened none",
    )
    .expect("dismissal was persisted");
}

#[test]
fn swiping_the_star_prompt_persists_dismissal() {
    let mut app = start(Forge::StarSucceeds);
    prompt_view(&mut app);
    app.drag("id:toast-title", point(px(190.0), px(0.0)))
        .expect("swipe away the toast");
    assert_dismissed(&mut app);
}

#[test]
fn escape_inside_the_star_prompt_persists_dismissal_once() {
    let mut app = start(Forge::StarSucceeds);
    prompt_view(&mut app);
    press(&mut app, "Inspect storage");
    let writes_before = storage_write_count(&app);
    app.press_key("Shift+Tab").expect("focus the toast");
    app.press_key("Escape").expect("dismiss the focused toast");
    app.press_key("Escape").expect("repeat during dismissal");
    assert_dismissed(&mut app);
    assert_eq!(storage_write_count(&app), writes_before + 1);
}

fn storage_write_count(app: &Headless) -> u64 {
    app.screen()
        .texts()
        .into_iter()
        .find_map(|text| text.strip_prefix("Storage writes: "))
        .expect("storage write count")
        .parse()
        .expect("numeric count")
}

fn text_node(app: &Headless, label: &str) -> LayoutNode {
    app.screen()
        .layout_nodes()
        .into_iter()
        .find(|node| node.text.as_ref().is_some_and(|t| t.text.text == label))
        .unwrap_or_else(|| panic!("missing laid-out text {label:?}"))
}

#[test]
fn star_uses_the_primary_button_at_the_end_of_the_stacked_action_row() {
    let mut app = start(Forge::StarSucceeds);
    prompt_view(&mut app);
    let description = text_node(&app, "Give us a star on GitHub to let us know!");
    let dismiss = text_node(&app, "Dismiss");
    let star = text_node(&app, "Star on GitHub");
    let color = |node: LayoutNode| node.text.expect("button text").text.uniform_color();
    assert!(
        dismiss.bounds.origin.x.0 > description.bounds.origin.x.0 + 100.0,
        "the action row must be aligned to the end"
    );
    assert!(star.bounds.origin.x.0 > dismiss.bounds.origin.x.0);
    assert_ne!(color(star), color(dismiss), "primary and ghost text colors");
}

#[test]
fn timeline_wheel_resets_idle_and_still_scrolls() {
    let mut app = start_fixture(Forge::StarSucceeds, false, true, false, false);
    app.wait_for("Timeline message 49")
        .expect("timeline mounted at end");
    sixth_send(&mut app);
    press(&mut app, "14999 ms");
    press(&mut app, "1 ms");
    let before = text_node(&app, "Timeline message 49").bounds.origin.y;
    app.wheel("id:timeline", point(px(0.0), px(-120.0)))
        .expect("wheel over timeline");
    assert!(
        text_node(&app, "Timeline message 49").bounds.origin.y > before,
        "timeline scroll still moves"
    );
    press(&mut app, "14999 ms");
    press(&mut app, "1 ms");
    assert!(
        !app.screen().shows(PROMPT),
        "wheel restarted the idle window"
    );
    press(&mut app, "14999 ms");
    assert!(!app.screen().shows(PROMPT));
    press(&mut app, "1 ms");
    app.wait_for(PROMPT).expect("30 seconds after scrolling");
}

#[test]
fn mobile_suspend_during_forge_check_holds_the_prompt_until_foreground_idle() {
    let mut app = start_fixture(Forge::StarSucceeds, false, false, true, false);
    sixth_send(&mut app);
    press(&mut app, "Inspect storage");
    app.wait_for(
        "Count 6, dismissed unset, primary checks 0, secondary checks 1, stars 0, opened none",
    )
    .expect("forge check still waiting for a reply");
    press(&mut app, "Suspend");
    press(&mut app, "Finish star check");
    idle(&mut app);
    assert!(
        !app.screen().shows(PROMPT),
        "backgrounded during forge check"
    );
    press(&mut app, "Resume");
    idle(&mut app);
    app.wait_for(PROMPT).expect("foreground idle after resume");
}

#[test]
fn two_model_launches_from_one_submission_count_once() {
    let mut app = start_fixture(Forge::StarSucceeds, false, false, false, true);
    press(&mut app, "Send fanout");
    press(&mut app, "Ack first launch");
    press(&mut app, "Ack second launch");
    press(&mut app, "Inspect storage");
    app.wait_for(
        "Count 1, dismissed unset, primary checks 0, secondary checks 0, stars 0, opened none",
    )
    .expect("two acknowledged launches shared the same submission");
}

#[test]
fn sixth_send_uses_its_environment_then_waits_for_foreground_idle_and_persists_dismissal() {
    let mut app = start(Forge::StarSucceeds);
    sixth_send(&mut app);
    press(&mut app, "Inspect storage");
    app.wait_for(
        "Count 6, dismissed unset, primary checks 0, secondary checks 1, stars 0, opened none",
    )
    .expect("checked only the sixth send's environment");

    press(&mut app, "Suspend");
    idle(&mut app);
    assert!(!app.screen().shows(PROMPT));
    press(&mut app, "Resume");
    idle(&mut app);
    app.wait_for(PROMPT)
        .expect("prompt after 30 seconds in foreground");
    press(&mut app, "Dismiss");
    gone(&mut app, PROMPT);

    press(&mut app, "Inspect storage");
    app.wait_for(
        "Count 6, dismissed true, primary checks 0, secondary checks 1, stars 0, opened none",
    )
    .expect("dismissal was persisted");
    drop(app);

    let mut restarted = start_with_dismissal(Forge::StarSucceeds, true);
    press(&mut restarted, "Send again");
    restarted
        .wait_for("Accepted sends 1")
        .expect("send after restart");
    idle(&mut restarted);
    press(&mut restarted, "Inspect storage");
    restarted
        .wait_for(
            "Count 6, dismissed true, primary checks 0, secondary checks 0, stars 0, opened none",
        )
        .expect("a new app launch honors dismissal");
    assert!(!restarted.screen().shows(PROMPT));
}

#[test]
fn a_missing_forge_suppresses_the_toast_and_already_starred_persists_dismissal() {
    for (forge, expected) in [
        (
            Forge::Missing,
            "Count 6, dismissed unset, primary checks 0, secondary checks 0, stars 0, opened none",
        ),
        (
            Forge::AlreadyStarred,
            "Count 6, dismissed true, primary checks 0, secondary checks 1, stars 0, opened none",
        ),
    ] {
        let mut app = start(forge);
        sixth_send(&mut app);
        idle(&mut app);
        assert!(!app.screen().shows(PROMPT));
        press(&mut app, "Inspect storage");
        app.wait_for(expected).expect("forge gate settled");
    }
}

#[test]
fn a_dismissal_written_during_idle_suppresses_the_toast() {
    let mut app = start(Forge::StarSucceeds);
    sixth_send(&mut app);
    press(&mut app, "Dismiss from another window");
    idle(&mut app);
    assert!(!app.screen().shows(PROMPT));
}

#[test]
fn star_success_thanks_in_place_and_failure_opens_through_the_fake_platform() {
    for forge in [Forge::StarSucceeds, Forge::StarFails] {
        let mut app = start(forge);
        sixth_send(&mut app);
        idle(&mut app);
        app.wait_for(PROMPT).expect("idle star prompt");
        press(&mut app, "Allow fake link open");
        press(&mut app, "Star on GitHub");
        let (thanks, opened) = match forge {
            Forge::StarSucceeds => (true, "none"),
            _ => (false, "https://github.com/pingdotgg/t3code"),
        };
        if thanks {
            app.wait_for("Thanks for the star!")
                .expect("success replaces the toast");
            app.fast_forward(Duration::from_millis(4_999))
                .expect("before thanks timeout");
            assert!(app.screen().shows("Thanks for the star!"));
            app.fast_forward(Duration::from_millis(1))
                .expect("thanks timeout");
            gone(&mut app, "Thanks for the star!");
        }
        gone(&mut app, PROMPT);
        press(&mut app, "Inspect storage");
        app.wait_for(&format!(
            "Count 6, dismissed true, primary checks 0, secondary checks 1, stars 1, opened {opened}"
        )).expect("star used the secondary session and only fallback used the host");
    }
}

#[test]
fn one_warning_tracks_slow_transport_acknowledgements_across_environments() {
    let mut app = start(Forge::Missing);
    press(&mut app, "Start short RPC");
    press(&mut app, "Start long RPC");
    press(&mut app, "14999 ms");
    assert!(!app.screen().shows(SLOW));
    press(&mut app, "1 ms");
    app.wait_for("1 request waiting longer than 15s.")
        .expect("ordinary threshold");
    press(&mut app, "Show requests");
    app.wait_for("server.probe · Primary machine")
        .expect("method and environment label");
    assert!(
        app.screen()
            .texts()
            .iter()
            .any(|text| text.starts_with("Started "))
    );

    press(&mut app, "104999 ms");
    assert!(app.screen().shows("1 request waiting longer than 15s."));
    press(&mut app, "1 ms");
    app.wait_for("2 requests waiting longer than 15s.")
        .expect("both slow, lower threshold");
    app.wait_for("server.refreshProviders · Second machine")
        .expect("second environment, same toast");
    press(&mut app, "Finish short RPC");
    app.wait_for("1 request waiting longer than 120s.")
        .expect("ordinary acknowledgement clears its detail");
    assert!(!app.screen().shows("server.probe · Primary machine"));

    press(&mut app, "Dismiss notification");
    gone(&mut app, SLOW);
    press(&mut app, "Start short RPC");
    press(&mut app, "14999 ms");
    press(&mut app, "1 ms");
    assert!(
        !app.screen().shows(SLOW),
        "manually dismissed until all slow calls settle"
    );
    press(&mut app, "Finish short RPC");
    press(&mut app, "Finish long RPC");
    app.wait_for("Long RPC settled")
        .expect("rejected call also completed");

    press(&mut app, "Start short RPC");
    press(&mut app, "14999 ms");
    press(&mut app, "1 ms");
    app.wait_for(SLOW)
        .expect("next slow group shows a fresh toast");
    press(&mut app, "Finish short RPC");
    gone(&mut app, SLOW);
}

#[test]
fn escape_in_an_older_notice_leaves_the_star_prompt_undismissed() {
    let mut app = start(Forge::StarSucceeds);
    press(&mut app, "Raise other notice");
    app.wait_for("Other notice").expect("older notice shown");
    prompt_view(&mut app);
    app.press("role:button[Show details]")
        .expect("expand the older notice");
    app.type_text("id:other-notice-input", "x")
        .expect("focus inside the older notice");
    app.press_key("Escape")
        .expect("Escape inside the older notice");
    app.fast_forward(Duration::from_millis(600))
        .expect("exit transition");
    let prompt_shown = app.screen().shows(PROMPT);
    let other_shown = app.screen().shows("Other notice");
    press(&mut app, "Inspect storage");
    app.settle();
    let storage = app
        .screen()
        .texts()
        .into_iter()
        .find(|text| text.starts_with("Count "))
        .map(|text| text.to_string());
    assert!(
        prompt_shown
            && !other_shown
            && storage
                .as_deref()
                .is_some_and(|s| s.contains("dismissed unset")),
        "star prompt shown={prompt_shown}, other notice shown={other_shown}, storage={storage:?}"
    );
}
