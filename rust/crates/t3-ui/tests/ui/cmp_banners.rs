//! CMP-BANNERS: stack ordering, overflow recovery and details interaction.
use crate::support::{DESKTOP, PHONE};
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::{Headless, LayoutNode};
use std::rc::Rc;
use t3_ui::i18n::Text as UiText;
use t3_ui::runtime::Shared;
use t3_ui::screens::composer::banners::{
    self, ComposerBannerGroup, ComposerBannerStackItem, NoticeContent, NoticeTextStyle,
    StackOptions,
};
use t3_ui::ui::{alert::composer_banner as banner, icon::Icon};

fn item(id: &str, title: &str, group: ComposerBannerGroup) -> Shared<ComposerBannerStackItem> {
    Shared(Rc::new(ComposerBannerStackItem {
        id: id.into(),
        variant: banner::Variant::Warning,
        group,
        icon: Icon::Info,
        custom_icon: None,
        title: NoticeContent::from(UiText::content(title.to_owned())),
        description: None,
        children: None,
        actions: None,
        dismiss_label: None,
        on_dismiss: None,
    }))
}

#[component]
fn BannerFixture() -> impl IntoElement {
    t3_ui::theme::install(&Default::default());
    let machine = signal(true);
    let notices = signal(true);
    let narrow = signal(true);
    let short = signal(false);

    let standalone = signal(0.0);
    view()
        .child(
            nsh_base::button()
                .accessibility_label(Some("Remove all notices".into()))
                .on_press(move || notices.set(false))
                .child(text(SharedString::from("Remove all notices"))),
        )
        .w_full()
        .h_full()
        .child(
            nsh_base::button()
                .accessibility_label(Some("Remove machine notice".into()))
                .on_press(move || machine.set(false))
                .child(text(SharedString::from("Remove machine notice"))),
        )
        .child(
            nsh_base::button()
                .accessibility_label(Some("Widen notice".into()))
                .on_press(move || narrow.set(false))
                .child(text(SharedString::from("Widen notice"))),
        )
        .child(
            nsh_base::button()
                .accessibility_label(Some("Replace content".into()))
                .on_press(move || short.set(true))
                .child(text(SharedString::from("Replace content"))),
        )
        .child(view().w_full().child(banners::composer_banner_stack(
            move || {
                if !notices.get() {
                    return Vec::new();
                }
                let mut items = vec![item(
                    "attention",
                    "Branch changed",
                    ComposerBannerGroup::Attention,
                )];
                if machine.get() {
                    items.push(item(
                        "environment",
                        "Offline",
                        ComposerBannerGroup::Environment,
                    ));
                }
                items
            },
            StackOptions {
                in_column: true,
                ..Default::default()
            },
        )))
        .child(banner::attachment(
            banner::AttachmentProps {
                in_column: true,
                last: true,
            },
            banner::root(Default::default(), |_| {
                text(SharedString::from("Approval drawer"))
            }),
        ))
        .child(
            view()
                .w(move || px(if narrow.get() { 64.0 } else { 600.0 }))
                .child(dynamic(move || {
                    let short = short.get();
                    untracked(move || {
                        banners::notice_text(
                            NoticeContent::from(UiText::content(if short {
                                "Ready".to_owned()
                            } else {
                                "Waiting on a subagent with a long name".to_owned()
                            })),
                            NoticeTextStyle::Title,
                            standalone,
                            "Show details".into(),
                        )
                    })
                })),
        )
}

fn start(window: (f32, f32)) -> Headless {
    let mut sets = t3_ui::registries();
    let mut fixtures = Registry::new();
    fixtures.register::<BannerFixture>();
    sets.push(fixtures);
    let mut config = EngineConfig {
        ui_sets: sets,
        clock: nsh_engine::Clock::manual(std::time::UNIX_EPOCH),
        viewport: size(px(window.0), px(window.1)),
        ..EngineConfig::new(Root::of::<BannerFixture>())
    };
    config.environment.os = if window == PHONE {
        nsh_core::platform::Os::Android
    } else {
        nsh_core::platform::Os::Linux
    };
    config.environment.idiom = if window == PHONE {
        nsh_core::platform::Idiom::Phone
    } else {
        nsh_core::platform::Idiom::Desktop
    };
    let mut app = Headless::start(config).expect("start");
    app.wait_for("Branch changed").expect("notices mounted");
    app
}
fn node(app: &Headless, id: &str) -> LayoutNode {
    app.screen()
        .layout_nodes()
        .into_iter()
        .find(|n| n.test_id.as_deref() == Some(id))
        .expect("notice layout")
}

#[test]
fn machine_notices_sort_first_and_removing_them_keeps_the_next_attachment() {
    for window in [PHONE, DESKTOP] {
        let mut app = start(window);
        assert!(
            node(&app, "environment").bounds.origin.y < node(&app, "attention").bounds.origin.y
        );
        app.press("role:button[Remove machine notice]")
            .expect("remove");
        assert!(!app.screen().shows("Offline"));
        assert!(app.screen().shows("Branch changed"));
        assert!(app.screen().shows("Approval drawer"));
        app.press("role:button[Remove all notices]")
            .expect("clear stack");
        assert!(!app.screen().shows("Branch changed"));
        assert!(app.screen().shows("Approval drawer"));
    }
}

#[test]
fn details_open_on_press_and_hover_and_leave_when_text_fits_or_changes() {
    for window in [PHONE, DESKTOP] {
        let mut app = start(window);
        app.wait_for("role:button[Show details]")
            .expect("overflow detected");
        app.press("role:button[Show details]")
            .expect("details press");
        app.wait_for("label:Notice details")
            .expect("full notice popup");
        app.press_key("escape").expect("dismiss popup");
        app.press("role:button[Widen notice]")
            .expect("grow text container");
        assert_eq!(app.screen().count("role:button[Show details]"), Ok(0));
    }
    let mut app = start(DESKTOP);
    app.hover("role:button[Show details]")
        .expect("hover trigger");
    app.wait_for("label:Notice details").expect("hover details");
    app.press_key("escape").expect("close");
    app.press("role:button[Replace content]").expect("replace");
    app.wait_for("Ready").expect("new content");
    assert_eq!(app.screen().count("role:button[Show details]"), Ok(0));
}

#[component]
fn ScriptNoticeFixture() -> impl IntoElement {
    t3_ui::theme::install(&Default::default());
    let no_banner = signal(0.0);
    let script = (0..400)
        .map(|line| format!("echo \"line {line}\""))
        .collect::<Vec<_>>()
        .join("\n");
    view()
        .w_full()
        .h_full()
        .justify_end()
        .items_end()
        .p(px(64.0))
        .child(view().w(px(640.0)).child(banners::notice_text(
            NoticeContent::from(UiText::content(script)),
            NoticeTextStyle::Title,
            no_banner,
            "Show script details".into(),
        )))
}

#[test]
fn multiline_details_stay_above_the_trigger_and_cap_the_long_content() {
    let mut sets = t3_ui::registries();
    let mut fixtures = Registry::new();
    fixtures.register::<ScriptNoticeFixture>();
    sets.push(fixtures);
    let mut config = EngineConfig {
        ui_sets: sets,
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        clock: nsh_engine::Clock::manual(std::time::UNIX_EPOCH),
        ..EngineConfig::new(Root::of::<ScriptNoticeFixture>())
    };
    config.environment.os = nsh_core::platform::Os::Linux;
    config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    let mut app = Headless::start(config).expect("start script notice");
    app.wait_for("role:button[Show script details]")
        .expect("multiline source is truncated");
    app.hover("role:button[Show script details]")
        .expect("hover details");
    app.wait_for("label:Notice details")
        .expect("full script popup");
    let trigger = app
        .screen()
        .id("role:button[Show script details]")
        .expect("trigger");
    let popup = app.screen().id("role:dialog").expect("popup surface");
    let nodes = app.screen().layout_nodes();
    let trigger = nodes
        .iter()
        .find(|n| n.id == trigger)
        .expect("trigger bounds")
        .bounds;
    let popup = nodes
        .iter()
        .find(|n| n.id == popup)
        .expect("popup bounds")
        .bounds;
    let gap = trigger.origin.y - (popup.origin.y + popup.size.height);
    assert!(gap >= px(0.0) && gap < px(8.0), "popup gap: {gap:?}");
    assert!(node(&app, "notice-details-content").bounds.size.height <= px(320.0));
}

#[component]
fn UsageLimitRecoveryComposerFixture() -> impl IntoElement {
    build_recovery_composer_fixture(false)
}

#[component]
fn DeferredUsageLimitRecoveryComposerFixture() -> impl IntoElement {
    build_recovery_composer_fixture(true)
}

fn build_recovery_composer_fixture(defer_redeem: bool) -> impl IntoElement {
    use futures::FutureExt;
    use serde_json::json;
    use t3_client::{
        ClientStore,
        composition::{ClientRuntime, Spawner},
        testing::{CallKind, environment::FakeEnvironment},
        types::{EnvironmentId, ThreadId, ThreadKey},
    };
    use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

    t3_ui::theme::install(&Default::default());
    let store = ClientStore::default();
    provide_context(t3_ui::runtime::Rt::new(
        store.clone(),
        Rc::new(t3_ui::runtime::backend::Unavailable("fixture".into())),
        t3_ui::runtime::host::Choice::Demo,
    ));
    provide_context(t3_ui::state::nav::Navigator::new(
        t3_ui::state::nav::Route::Home,
    ));
    let owner = Owner::current();
    let spawner: Spawner = Rc::new(move |f| {
        owner.run(|| {
            spawn(f);
        })
    });
    let server = FakeEnvironment::new("recovery-env", spawner.clone());
    server.platform().fake.advance(1_781_913_600_000);
    server.set_permissions(&[
        "orchestration:read",
        "orchestration:operate",
        "providers:manage",
    ]);
    server.register("orchestration.dispatchCommand", CallKind::Unary);
    server.reply("orchestration.dispatchCommand", Ok(json!({"sequence": 1})));
    server.register("provider.consumeResetCredit", CallKind::Unary);
    let external_reply = if defer_redeem {
        stored(Some(server.defer_reply("provider.consumeResetCredit")))
    } else {
        server.reply(
            "provider.consumeResetCredit",
            Ok(json!({"outcome": "reset"})),
        );
        stored(None)
    };
    server.edit_config(|config| {
        config["providers"] = json!([
            {
                "instanceId": "claude-a",
                "driver": "claudeAgent",
                "enabled": true,
                "installed": true,
                "version": "2.1.301",
                "status": "ready",
                "auth": {"status": "authenticated", "email": "alpha@example.invalid"},
                "checkedAt": "2026-06-20T00:00:00Z",
                "models": [],
                "skills": [],
                "slashCommands": [],
                "usageLimits": {
                    "checkedAt": "2026-06-20T00:00:00Z",
                    "windows": [{"id":"five_hour","kind":"session","label":"Session","usedPercent":100}],
                    "resetCredits": {
                        "availableCount": 1,
                        "options": [{
                            "creditId": "grant-a",
                            "label": "Session reset",
                            "description": "Clears the 5-hour session window.",
                            "availableCount": 1
                        }]
                    }
                }
            },
            {
                "instanceId": "claude-b",
                "driver": "claudeAgent",
                "enabled": true,
                "installed": true,
                "version": "2.1.301",
                "status": "ready",
                "auth": {"status": "authenticated", "email": "beta@example.invalid"},
                "checkedAt": "2026-06-20T00:00:00Z",
                "models": [],
                "skills": [],
                "slashCommands": [],
                "usageLimits": {
                    "checkedAt": "2026-06-20T00:00:00Z",
                    "windows": [{"id":"five_hour","kind":"session","label":"Session","usedPercent":100}],
                    "resetCredits": {
                        "availableCount": 2,
                        "options": [{
                            "creditId": "grant-b",
                            "label": "Weekly reset",
                            "description": "Clears weekly.",
                            "availableCount": 2
                        }]
                    }
                }
            }
        ]);
    });

    let client = ClientRuntime::new(
        server.platform(),
        store,
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let key = ThreadKey {
        environment: EnvironmentId("recovery-env".into()),
        thread: ThreadId("thread-limit".into()),
    };
    let pair_client = client.clone();
    let pair_key = key.clone();
    let pairing = client.pair(server.pairing());
    spawner(
        async move {
            pairing.await.expect("pair recovery env");
            let session = pair_client
                .store()
                .snapshot()
                .environments
                .get(&pair_key.environment)
                .expect("session")
                .session;
            let mut proj = t3_client::testing::environment::projection(
                "thread-limit",
                "Rate-limited thread",
                json!([]),
                json!([{
                    "id": "err-1",
                    "threadId": "thread-limit",
                    "runId": "run-1",
                    "nodeId": "node-1",
                    "providerThreadId": null,
                    "providerTurnId": null,
                    "nativeItemRef": null,
                    "parentItemId": null,
                    "ordinal": 1,
                    "type": "error",
                    "status": "failed",
                    "title": null,
                    "startedAt": "2026-06-20T00:00:00Z",
                    "completedAt": null,
                    "updatedAt": "2026-06-20T00:00:00Z",
                    "failure": {
                        "class": "usage_limit",
                        "message": "Usage limit reached",
                        "code": null,
                        "retryable": null,
                        "resetAt": "2026-06-20T02:00:00Z"
                    }
                }]),
            );
            proj["thread"]["providerInstanceId"] = json!("claude-a");
            proj["thread"]["modelSelection"] =
                json!({"instanceId": "claude-a", "model": "claude-haiku-5-5"});
            proj["runs"] = json!([{
                "id": "run-1",
                "threadId": "thread-limit",
                "ordinal": 1,
                "providerInstanceId": "claude-a",
                "modelSelection": {"instanceId": "claude-a", "model": "claude-haiku-5-5"},
                "providerThreadId": null,
                "userMessageId": "msg-1",
                "rootNodeId": "node-1",
                "activeAttemptId": null,
                "status": "failed",
                "requestedAt": "2026-06-20T00:00:00Z",
                "startedAt": "2026-06-20T00:00:00Z",
                "completedAt": "2026-06-20T00:00:00Z",
                "checkpointId": null,
                "contextHandoffId": null
            }]);
            let projection: t3_contracts::orchestration_v2::OrchestrationV2ThreadProjection =
                serde_json::from_value(proj).expect("valid projection");
            pair_client
                .store()
                .update_thread(&pair_key, session, |state| {
                    state.projection = Some(Rc::new(projection));
                    true
                });
        }
        .boxed_local(),
    );

    let inspect = signal(String::new());
    let ext_client = client.clone();
    let ext_spawn = spawner.clone();
    on_key("ctrl+shift+e", move |_| {
        let env = EnvironmentId("recovery-env".into());
        let input: t3_contracts::provider_usage_limits::ProviderConsumeResetCreditInput =
            serde_json::from_value(json!({"instanceId": "claude-a", "creditId": "grant-a"}))
                .expect("external input");
        let binding = ext_client
            .bind_reset_credit(&env, input.clone())
            .expect("bind external redeem");
        let target = t3_client::composition::usage::ResetCreditTarget {
            environment_id: env,
            input,
        };
        let op = ext_client.consume_reset_credit(&binding, &target);
        ext_spawn(
            async move {
                let _ = op.await;
            }
            .boxed_local(),
        );
    });
    on_key("ctrl+shift+r", move |_| {
        if let Some(reply) = external_reply.replace(None) {
            let _ = reply.send(Ok(json!({"outcome": "reset"})));
        }
    });
    let check_server = server.clone();
    on_key("ctrl+shift+q", move |_| {
        let redeems = check_server.calls("provider.consumeResetCredit");
        let dispatches = check_server.calls("orchestration.dispatchCommand");
        let summary = format!(
            "redeems={} last={:?} dispatches={}",
            redeems.len(),
            redeems
                .last()
                .map(|v| (v["instanceId"].as_str(), v["creditId"].as_str())),
            dispatches.len(),
        );
        inspect.set(summary);
    });

    t3_ui::ui::toast::toast_provider(
        view()
            .w_full()
            .h_full()
            .child(text(move || inspect.get()))
            .child(t3_ui::screens::thread::composer::thread_composer(
                client, key,
            )),
        t3_ui::ui::toast::Position::TopRight,
    )
}

#[test]
fn usage_limit_recovery_banner_renders_recovery_and_redeems_thread_credit() {
    let mut sets = t3_ui::registries();
    let mut fixtures = Registry::new();
    fixtures.register::<UsageLimitRecoveryComposerFixture>();
    sets.push(fixtures);
    let config = EngineConfig {
        ui_sets: sets,
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        clock: nsh_engine::Clock::manual(std::time::UNIX_EPOCH),
        ..EngineConfig::new(Root::of::<UsageLimitRecoveryComposerFixture>())
    };
    let mut app = Headless::start(config).expect("start recovery composer");
    app.wait_for("Usage limit reached")
        .expect("usage limit recovery banner");
    app.wait_for("role:button[Resume at reset]")
        .expect("resume button");
    app.wait_for("role:button[Snooze until reset]")
        .expect("snooze button");
    app.wait_for("role:button[Use]")
        .expect("thread credit button");

    app.press("role:button[Resume at reset]")
        .expect("toggle auto-resume");
    app.press("role:button[Use]").expect("open credit confirm");
    app.wait_for("Use a reset credit?")
        .expect("credit confirm dialog");
    app.press("role:button[Use credit]")
        .expect("confirm credit redeem");
    app.wait_for("Reset applied. Your windows have cleared.")
        .expect("redeem outcome");
    app.press_key("ctrl+shift+q").expect("inspect rpcs");
    app.wait_for("redeems=1 last=Some((Some(\"claude-a\"), Some(\"grant-a\"))) dispatches=1")
        .expect("exact scoped rpc calls");
}

#[test]
fn usage_limit_recovery_banner_reflects_external_redemption_busy_state() {
    let mut sets = t3_ui::registries();
    let mut fixtures = Registry::new();
    fixtures.register::<DeferredUsageLimitRecoveryComposerFixture>();
    sets.push(fixtures);
    let config = EngineConfig {
        ui_sets: sets,
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        clock: nsh_engine::Clock::manual(std::time::UNIX_EPOCH),
        ..EngineConfig::new(Root::of::<DeferredUsageLimitRecoveryComposerFixture>())
    };
    let mut app = Headless::start(config).expect("start recovery composer");
    app.wait_for("role:button[Use]")
        .expect("initial thread credit button");

    // Start a redemption outside the composer (e.g. from the Usage screen). The composer's
    // `reset_credit_changes()` subscription must flip the banner button to disabled "Using…"
    // and back to "Use" once completed (kills Z08).
    app.press_key("ctrl+shift+e")
        .expect("start external redemption");
    app.wait_for("role:button[Using…]")
        .expect("Z08: banner must reflect external busy state via reset_credit_changes");
    assert!(
        app.screen()
            .accessibility_state("role:button[Using…]")
            .expect("busy button state")
            .disabled
    );
    app.press_key("ctrl+shift+r")
        .expect("finish external redemption");
    app.wait_for("role:button[Use]")
        .expect("Z08: banner must clear busy state once external redemption finishes");
}
