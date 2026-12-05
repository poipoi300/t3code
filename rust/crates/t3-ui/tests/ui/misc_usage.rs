//! Usage through the real paired client, with reports arriving over its socket.
use crate::support::{DESKTOP, PHONE};
use futures::FutureExt;
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::json;
use std::rc::Rc;
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    testing::{CallKind, environment::FakeEnvironment},
};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;
use t3_ui::{
    screens::usage,
    state::nav::{Navigator, Route},
    theme,
};

fn usage_spawner() -> Spawner {
    let owner = Owner::current();
    Rc::new(move |f| {
        owner.run(|| {
            spawn(f);
        })
    })
}

#[component]
fn UsageFixture() -> impl IntoElement {
    build_usage_fixture(false)
}

#[component]
fn BusyUsageFixture() -> impl IntoElement {
    build_usage_fixture(true)
}

fn build_usage_fixture(defer_save: bool) -> impl IntoElement {
    theme::install(&theme::ThemeChoice::default());
    let nav = Navigator::new(Route::Usage);
    provide_context(nav);
    let keys = usage_bindings(nav);
    keys.register(t3_ui::keys::bindings::Scope::default().command(
        "workspace.focusNext",
        |event| {
            event.claim();
            true
        },
    ));
    on_key("ctrl+shift+s", move |_| {
        nav.open(Route::Settings(t3_ui::state::nav::SettingsPage::General));
    });
    let spawner = usage_spawner();
    let server = FakeEnvironment::new("machine", spawner.clone());
    server.platform().fake.advance(1_781_913_600_000);
    server.set_permissions(&["orchestration:read", "diagnostics:read", "settings:write"]);
    server.edit_config(|config| {
        config["usageLimitSources"]=json!([{"id":"hub","kind":"cliproxy","label":"Accounts","checkedAt":"2026-06-20T00:00:00Z","accounts":[{"id":"personal","driver":"codex","usageLimits":{"checkedAt":"2026-06-20T00:00:00Z","windows":[{"id":"week","kind":"weekly","label":"Weekly plan","usedPercent":32,"resetsAt":"2026-06-21T00:00:00Z","windowDurationMins":10080}]}}]}]);
    });
    server.register("server.getUsageSummary", CallKind::Unary);
    {
        server.reply("server.getUsageSummary",Ok(json!({
            "contractVersion":6,"readAt":"2026-06-20T00:00:00Z","timeZone":"UTC","sinceDay":"2026-05-22","untilDay":"2026-06-20",
            "sources":[{"fingerprint":{"hostId":"host","provider":"codex","resolvedHomePath":"/transcripts","volumeId":"disk"},"status":"ok","scannedFiles":1,"skippedFiles":0,"malformedRecords":0,"distinctSessions":1234,"message":null},{"fingerprint":{"hostId":"host","provider":"claude","resolvedHomePath":"/claude","volumeId":"disk"},"status":"ok","scannedFiles":1,"skippedFiles":0,"malformedRecords":0,"distinctSessions":2,"message":null}],
            "buckets":[{"provider":"codex","day":"2026-06-20","model":"fixture-model","costUsd":3.5,"cacheSavingsUsd":0.25,"fastCostUsd":1,"speedPremiumUsd":0.125,"costSource":"modelPriced","records":1,"unpricedRecords":0,"sessions":1,"totals":{"uncachedInputTokens":50,"cachedInputTokens":30,"cacheCreationTokens":0,"outputTokens":20,"reasoningTokens":10}},
                {"provider":"codex","day":"2026-06-20","model":"a-fewer","costUsd":0,"cacheSavingsUsd":0,"costSource":"unpriced","records":1,"unpricedRecords":1,"sessions":1,"totals":{"uncachedInputTokens":1,"cachedInputTokens":0,"cacheCreationTokens":0,"outputTokens":0,"reasoningTokens":0}},
                {"provider":"codex","day":"2026-06-20","model":"z-more","costUsd":0,"cacheSavingsUsd":0,"costSource":"unpriced","records":1,"unpricedRecords":1,"sessions":1,"totals":{"uncachedInputTokens":10,"cachedInputTokens":0,"cacheCreationTokens":0,"outputTokens":0,"reasoningTokens":0}}],
            "pricing":{"status":"fresh","source":"fixture","knownModels":1,"fetchedAt":null},"scanDurationMs":1
        })));
    }
    let mut saved = serde_json::to_value(t3_contracts::settings::ServerSettings::default())
        .expect("serializable default settings");
    saved["usagePriceOverrides"] =
        json!({"local-model":{"inputCostPerMillionTokens":0.5,"outputCostPerMillionTokens":2}});
    server.register("server.updateSettings", CallKind::Unary);
    let reply = if defer_save {
        stored(Some(server.defer_reply("server.updateSettings")))
    } else {
        server.reply("server.updateSettings", Ok(saved.clone()));
        stored(None)
    };
    server.register("server.refreshUsageRates", CallKind::Unary);
    server.reply(
        "server.refreshUsageRates",
        Ok(json!({"status":"fresh","source":"fixture","knownModels":1,"fetchedAt":null})),
    );
    for _ in 0..2 {
        server.reply(
            "server.getUsageSummary",
            Err(json!({"message": "temporary failure"})),
        );
    }
    server.register("server.refreshProviders", CallKind::Unary);
    for _ in 0..2 {
        server.reply("server.refreshProviders", Ok(json!({"providers":[]})));
    }
    let client = ClientRuntime::new(
        server.platform(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let config_store = client.store().clone();
    let seen = signal("");
    let changes = config_store.clone();
    on_key("ctrl+shift+r", move |_| {
        let snapshot = changes.snapshot();
        let (id, env) = snapshot
            .environments
            .first_key_value()
            .expect("paired environment");
        let mut config = env.config.as_deref().expect("configured").clone();
        config.environment.capabilities.usage_model_aliases =
            Some(config.environment.capabilities.usage_model_aliases != Some(true));
        assert!(changes.set_config(id, env.session, config));
        seen.set("Capabilities refreshed");
    });
    let clock = server.platform().fake;
    let hours = clock.clone();
    on_key("ctrl+shift+a", move |_| hours.advance(2 * 60 * 60 * 1000));
    on_key("ctrl+shift+y", move |_| clock.advance(24 * 60 * 60 * 1000));
    let limits_wire = server.clone();
    on_key("ctrl+shift+l", move |_| {
        assert_eq!(
            limits_wire.calls("server.refreshProviders"),
            [json!({}), json!({})]
        );
        seen.set("Limits refreshed twice");
    });
    let answer = saved.clone();
    on_key("ctrl+shift+d", move |_| {
        if let Some(reply) = reply.replace(None) {
            reply.send(Ok(answer.clone())).expect("save still pending");
        }
    });
    let wire = server.clone();
    on_key("ctrl+shift+c", move |_| {
        seen.set(if wire.calls("server.getUsageSummary").is_empty() {
            "No background summary"
        } else {
            "Unexpected background summary"
        });
    });
    let pairing = client.pair(server.pairing());
    on_key("ctrl+shift+i", move |_| {
        assert_eq!(
            server.calls("server.updateSettings"),
            [
                json!({"patch":{"usagePriceOverrides":{"local-model":{"inputCostPerMillionTokens":0.5,"outputCostPerMillionTokens":2}}}})
            ]
        );
        // Deliver the settings notification independently of the mutation reply, as the server does.
        let snapshot = config_store.snapshot();
        let (id, env) = snapshot
            .environments
            .first_key_value()
            .expect("paired machine");
        let mut config = env.config.as_deref().expect("loaded config").clone();
        config.settings = serde_json::from_value(saved.clone()).expect("valid saved settings");
        assert!(config_store.set_config(id, env.session, config));
        seen.set("Price saved to machine");
    });
    spawner(
        async move {
            pairing.await.expect("pair usage server");
        }
        .boxed_local(),
    );
    view()
        .flex_1()
        .child(t3_ui::keys::bindings::bindings_host(keys))
        .child(when(
            move || nav.stack.with(|stack| stack.contains(&Route::Usage)),
            move || usage::screen_for(&client),
        ))
        .child(text(move || nav.top().path()))
        .child(text(move || seen.get()))
}

fn headless(root: Root, window: (f32, f32)) -> Headless {
    let mut config = EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(window.0), px(window.1)),
        ..EngineConfig::new(root)
    };
    config.environment.os = nsh_core::platform::Os::Linux;
    if window == DESKTOP {
        config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    }
    Headless::start(config).expect("headless usage")
}

fn start(window: (f32, f32)) -> Headless {
    headless(Root::of::<UsageFixture>(), window)
}
fn browse(window: (f32, f32)) {
    let mut app = start(window);
    app.wait_for("Weekly plan").expect("paired provider limit");
    assert!(app.screen().shows("68%"));
    app.press("role:button[personal]")
        .expect("inspect account limit");
    app.wait_for("resets in 1d 0h")
        .expect("reset relative to the client clock");
    assert!(app.screen().shows("14% time remaining"));
    assert!(app.screen().shows("Via Accounts"));
    app.press_key("ctrl+shift+r")
        .expect("refresh unrelated settings");
    app.wait_for("Capabilities refreshed")
        .expect("config update delivered");
    assert!(
        app.screen().shows("14% time remaining"),
        "expanded account keeps its state"
    );
    assert!(app.screen().shows("+32% of pool"));
    app.press("label:Refresh limits").expect("refresh limits");
    app.press_key("ctrl+shift+l")
        .expect("check limit refreshes");
    app.wait_for("Limits refreshed twice")
        .expect("automatic and manual refresh");
    if window == PHONE {
        app.press("label:Usage metric")
            .expect("compact metric picker");
    }
    app.press("Cost").expect("cost metric");
    app.wait_for("fixture-model").expect("server summary");
    assert!(app.screen().shows("$3.50"));
    assert!(app.screen().shows("1,236 sessions · API estimate"));
    assert!(app.screen().shows("Premium $0.13"));
    if window == DESKTOP {
        app.hover("label:Daily cost").expect("inspect chart");
        app.wait_for("Codex · $0.00")
            .expect("chart point breakdown");
    }
    app.press("fixture-model").expect("model detail");
    app.wait_for("Cache hit").expect("model stats");
    assert!(app.screen().shows("100"));
    assert!(app.screen().shows("Tokens by type"));
    assert!(app.screen().shows("Codex · 100.0% of cost"));
}
#[test]
fn desktop_reads_limits_usage_and_model_detail() {
    browse(DESKTOP);
}
#[test]
fn phone_reads_limits_usage_and_model_detail() {
    browse(PHONE);
}

fn edit_price(window: (f32, f32)) {
    let mut app = start(window);
    app.wait_for("Weekly plan").expect("connected");
    app.press("role:button[All environments]")
        .expect("scope menu");
    app.press_key("ctrl+shift+r").expect("publish config");
    app.wait_for("Capabilities refreshed")
        .expect("refresh delivered");
    app.press("Model prices").expect("open price editor");
    app.wait_for("Custom model prices").expect("price dialog");
    app.press("label:Add model price").expect("new price");
    app.type_text("label:Model ID", "local-model")
        .expect("model id");
    app.type_text("label:Input", "0.5").expect("input rate");
    app.type_text("label:Output", "2").expect("output rate");
    app.press("role:button[Save]").expect("save price");
    app.wait_for("Fake host: Saved")
        .expect("confirmed settings write");
    app.press_key("ctrl+shift+i")
        .expect("check server mutation");
    app.wait_for("Price saved to machine").expect("exact patch");
    app.wait_for("role:button[local-model]")
        .expect("saved model appears in the price list");
}
#[test]
fn desktop_edits_model_prices() {
    edit_price(DESKTOP);
}
#[test]
fn phone_edits_model_prices() {
    edit_price(PHONE);
}

#[component]
fn MixedFixture() -> impl IntoElement {
    theme::install(&theme::ThemeChoice::default());
    provide_context(Navigator::new(Route::Usage));
    let spawner = usage_spawner();
    let first = FakeEnvironment::new("a", spawner.clone());
    let second = FakeEnvironment::at_origin("b", "https://other.test", spawner.clone());
    for (server, label, alias) in [(&first, "Home", true), (&second, "Work", false)] {
        server.set_permissions(&["orchestration:read", "diagnostics:read", "settings:write"]);
        server.edit_config(|c|{
            c["environment"]["label"]=json!(label);
            c["environment"]["capabilities"]["usageModelAliases"]=json!(alias);
            c["settings"]["usagePriceOverrides"] = json!({
                "cached": {"inputCostPerMillionTokens": 1, "outputCostPerMillionTokens": 2,
                    "cacheReadCostPerMillionTokens": if alias { 3 } else { 4 },
                    "cacheWriteCostPerMillionTokens": if alias { 5 } else { 6 }}
            });
            if alias {
                c["settings"]["usageModelAliases"] = json!({"mapped": "canonical"});
            } else {
                c["settings"]["usagePriceOverrides"]["mapped"] =
                    json!({"inputCostPerMillionTokens": 1, "outputCostPerMillionTokens": 2});
            }
            c["usageLimitSources"]=json!([{"id":"hub","kind":"cliproxy","label":"Hub","checkedAt":"2026-06-20T00:00:00Z","accounts":[]}]);
        });
        server.register("server.getUsageSummary", CallKind::Unary);
        server.register("server.refreshUsageRates", CallKind::Unary);
        server.reply(
            "server.refreshUsageRates",
            Ok(json!({"status":"fresh","source":"fixture","knownModels":1,"fetchedAt":null})),
        );
        for _ in 0..12 {
            server.reply(
                "server.getUsageSummary",
                Err(json!({"message":"internal diagnostic details"})),
            );
        }
        let mut saved = serde_json::to_value(t3_contracts::settings::ServerSettings::default())
            .expect("default settings");
        saved["usageModelAliases"] = json!({"short":"canonical"});
        saved["usagePriceOverrides"] = json!({
            "cached": {"inputCostPerMillionTokens": 1, "outputCostPerMillionTokens": 2}
        });
        if label == "Work" {
            saved["usagePriceOverrides"]["one-host"] =
                json!({"inputCostPerMillionTokens":1.25,"outputCostPerMillionTokens":2});
        }
        server.reply("server.updateSettings", Ok(saved.clone()));
        server.reply("server.updateSettings", Ok(saved));
    }
    let client = ClientRuntime::new(
        first.platform().with_environment(&second),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let paired = client.clone();
    let a = first.pairing();
    let b = second.pairing();
    let ready = signal("");
    spawner(
        async move {
            paired.pair(a).await.expect("pair Home");
            paired.pair(b).await.expect("pair Work");
            ready.set("Both machines paired");
        }
        .boxed_local(),
    );
    let store = client.store().clone();
    let status = signal("");
    let updates = store.clone();
    let stage = signal(0);
    on_key("ctrl+shift+p", move |_| {
        let snap = updates.snapshot();
        let (id, env) = snap
            .environments
            .iter()
            .find(|(id, _)| id.0 == "a")
            .expect("Home");
        let mut config = env.config.as_deref().expect("loaded Home").clone();
        let mut settings = serde_json::to_value(&config.settings).expect("settings");
        if stage.get_untracked() == 0 {
            settings["usagePriceOverrides"]["cached"]["inputCostPerMillionTokens"] = json!(11);
        } else {
            settings["usageModelAliases"]["mapped"] = json!("other-model");
        }
        config.settings = serde_json::from_value(settings).expect("valid config");
        assert!(updates.set_config(id, env.session, config));
        stage.update(|n| *n += 1);
    });
    let home = first.clone();
    let work = second.clone();
    on_key("ctrl+shift+o", move |_| {
        status.set(
            match (
                home.calls("server.getUsageSummary").len(),
                work.calls("server.getUsageSummary").len(),
                home.calls("server.refreshUsageRates").len(),
                work.calls("server.refreshUsageRates").len(),
            ) {
                (2, 2, 0, 0) => "Home 2, Work 2, no rates refreshed",
                (4, 2, 0, 0) => "Home 4, Work 2, no rates refreshed",
                (6, 2, 0, 0) => "Home 6, Work 2, no rates refreshed",
                (2, 4, 0, 1) => "Only Work refreshed rates and summary",
                _ => "Unexpected usage calls",
            },
        );
    });
    let home = first.clone();
    let work = second.clone();
    on_key("ctrl+shift+m", move |_| {
        assert_eq!(
            home.calls("server.updateSettings"),
            [
                json!({"patch":{"usageModelAliases":{"mapped":null}}}),
                json!({"patch":{"usagePriceOverrides":{"cached":{"inputCostPerMillionTokens":1,"outputCostPerMillionTokens":2}}}})
            ]
        );
        assert_eq!(
            work.calls("server.updateSettings"),
            [
                json!({"patch":{"usagePriceOverrides":{"cached":{"inputCostPerMillionTokens":1,"outputCostPerMillionTokens":2}}}})
            ]
        );
        status.set("Mixed alias and both optional rates cleared");
    });
    on_key("ctrl+shift+r", move |_| {
        let snap = store.snapshot();
        let (id, env) = snap
            .environments
            .iter()
            .find(|(id, _)| id.0 == "b")
            .expect("Work");
        let mut config = env.config.as_deref().expect("loaded Work").clone();
        config.environment.capabilities.usage_model_aliases = Some(true);
        assert!(store.set_config(id, env.session, config));
        status.set("Work upgraded");
    });
    let home = first.clone();
    let work = second.clone();
    on_key("ctrl+shift+j", move |_| {
        assert!(home.calls("server.updateSettings").is_empty());
        assert_eq!(
            work.calls("server.updateSettings"),
            [
                json!({"patch":{"usagePriceOverrides":{"one-host":{"inputCostPerMillionTokens":1.25,"outputCostPerMillionTokens":2}}}})
            ]
        );
        status.set("Price written only to Work");
    });
    on_key("ctrl+shift+i", move |_| {
        let expected = json!({"patch":{"usageModelAliases":{"short":"canonical"}}});
        for server in [&first, &second] {
            assert_eq!(
                server.calls("server.updateSettings").as_slice(),
                std::slice::from_ref(&expected)
            );
        }
        status.set("Both destinations saved once");
    });
    view()
        .flex_1()
        .child(usage::screen_for(&client))
        .child(text(move || status.get()))
        .child(text(move || ready.get()))
}
fn mixed(window: (f32, f32)) -> Headless {
    headless(Root::of::<MixedFixture>(), window)
}
fn partially_saved(window: (f32, f32)) -> Headless {
    let mut app = mixed(window);
    app.wait_for("Both machines paired").expect("paired both");
    app.press("role:button[All environments]").expect("menu");
    app.press("Model prices").expect("prices");
    app.press("label:Add model price").expect("add price");
    app.type_text("label:Model ID", "short")
        .expect("enter model");
    app.type_text("label:Map to", "canonical")
        .expect("enter alias");
    app.press("role:button[Save]").expect("save");
    app.wait_for("role:button[Retry failed]")
        .expect("Work refused; can retry");
    app
}
#[test]
fn editing_after_a_partial_save_starts_a_new_attempt() {
    for window in [DESKTOP, PHONE] {
        let mut app = partially_saved(window);
        app.type_text("label:Map to", "-revised")
            .expect("edit after refusal");
        app.wait_for("role:button[Save]")
            .expect("new draft can be saved to all targets");
        assert_eq!(app.screen().count("role:button[Retry failed]"), Ok(0));
    }
}
#[test]
fn refused_destination_retries_independently() {
    for window in [DESKTOP, PHONE] {
        let mut app = partially_saved(window);
        app.press_key("ctrl+shift+r").expect("upgrade Work");
        app.wait_for("Work upgraded").expect("new settings");
        app.press("role:button[Retry failed]").expect("retry Work");
        app.wait_for("Fake host: Saved\nFake host: Saved")
            .expect("both statuses retained");
        app.press_key("ctrl+shift+i").expect("inspect writes");
        app.wait_for("Both destinations saved once")
            .expect("no duplicate writes");
    }
}
#[test]
fn failed_summaries_use_public_copy() {
    for window in [DESKTOP, PHONE] {
        let mut app = mixed(window);
        app.wait_for("Both machines paired")
            .expect("paired environments");
        if window == PHONE {
            app.press("label:Usage metric").expect("metric select");
        }
        app.press("Cost").expect("cost metric");
        app.wait_for("Fake host: This environment could not report usage.")
            .expect("public failure");
    }
}

#[component]
fn PendingFixture() -> impl IntoElement {
    theme::install(&theme::ThemeChoice::default());
    provide_context(Navigator::new(Route::Usage));
    let spawner = usage_spawner();
    let server = FakeEnvironment::new("empty", spawner.clone());
    server.platform().fake.advance(1_781_913_600_000);
    server.set_permissions(&["orchestration:read", "diagnostics:read"]);
    server.register("server.getUsageSummary", CallKind::Unary);
    let reply = stored(Some(server.defer_reply("server.getUsageSummary")));
    let next_reply = stored(Some(server.defer_reply("server.getUsageSummary")));
    let wire = server.clone();
    on_key("ctrl+shift+r", move |_| {
        let calls = wire.calls("server.getUsageSummary");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["sinceDay"], "2026-05-22");
        reply.replace(None).expect("pending report").send(Ok(json!({
            "contractVersion":6,"readAt":"2026-06-20T00:00:00Z","timeZone":"UTC",
            "sinceDay":"2026-05-22","untilDay":"2026-06-20","sources":[],"buckets":[],
            "pricing":{"status":"fresh","source":"fixture","knownModels":0,"fetchedAt":null},"scanDurationMs":1
        }))).expect("report still pending");
    });
    let wire = server.clone();
    on_key("ctrl+shift+y", move |_| {
        let calls = wire.calls("server.getUsageSummary");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1]["sinceDay"], "2026-06-14");
        assert_eq!(calls[1]["untilDay"], "2026-06-20");
        assert_eq!(calls[1]["resolution"], "day");
        next_reply.replace(None).expect("pending weekly report").send(Ok(json!({
            "contractVersion":6,"readAt":"2026-06-20T00:00:00Z","timeZone":"UTC",
            "sinceDay":"2026-06-14","untilDay":"2026-06-20","sources":[],"buckets":[],
            "pricing":{"status":"fresh","source":"fixture","knownModels":0,"fetchedAt":null},"scanDurationMs":1
        }))).expect("weekly report still pending");
    });
    let client = ClientRuntime::new(
        server.platform(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let pairing = client.pair(server.pairing());
    let ready = signal("");
    spawner(
        async move {
            pairing.await.expect("pair usage server");
            ready.set("Ready to report");
        }
        .boxed_local(),
    );
    view()
        .flex_1()
        .child(usage::screen_for(&client))
        .child(text(move || ready.get()))
}

#[test]
fn cold_usage_shows_a_loading_overview_before_the_empty_report() {
    for window in [DESKTOP, PHONE] {
        let mut app = headless(Root::of::<PendingFixture>(), window);
        app.wait_for("Ready to report").expect("paired");
        if window == PHONE {
            app.press("label:Usage metric")
                .expect("can select a metric");
        }
        app.press("Cost").expect("switch to cost");
        app.wait_for("Updating…").expect("pending report");
        assert!(app.screen().shows("Processed tokens"));
        assert!(!app.screen().shows("No activity in this window."));
        assert!(!app.screen().shows("$0.00"));
        app.press_key("ctrl+shift+r").expect("deliver empty result");
        app.wait_for("No activity in this window.")
            .expect("empty report");
        assert!(app.screen().shows("$0.00"));
        assert!(!app.screen().shows("Updating…"));
    }
}

#[test]
fn changing_the_period_keeps_the_answered_window_while_the_next_window_loads() {
    let mut app = headless(Root::of::<PendingFixture>(), DESKTOP);
    app.wait_for("Ready to report").expect("paired");
    app.press("Cost").expect("switch to cost");
    app.wait_for("Updating…").expect("pending report");
    app.press_key("ctrl+shift+r")
        .expect("deliver monthly result");
    app.wait_for("No activity in this window.")
        .expect("monthly result");
    app.press("7 days").expect("switch to week");
    app.wait_for("Updating…").expect("weekly report pending");
    assert!(
        app.screen().shows("$0.00"),
        "the answered window remains visible"
    );
    app.press_key("ctrl+shift+y")
        .expect("deliver weekly result");
    app.wait_for("text:Jun 14")
        .expect("weekly chart replaces the retained window");
    assert!(!app.screen().shows("Updating…"));
}

#[test]
fn usage_footer_returns_to_its_origin_and_keyboard_opens_usage() {
    for window in [DESKTOP, PHONE] {
        let mut app = headless(Root::of::<EntryFixture>(), window);
        app.wait_for("text:/new").expect("origin mounted");
        app.press("role:button[Usage]").expect("footer entry");
        app.wait_for("text:/usage").expect("usage opens");
        app.press("role:button[Close]").expect("close usage");
        app.wait_for("text:/new")
            .expect("returns to the underlying route");
        app.press_key("ctrl+u").expect("keyboard entry");
        app.wait_for("text:/usage")
            .expect("configured usage binding");
        app.press_key("ctrl+u").expect("keyboard close");
        app.wait_for("text:/new").expect("configured back binding");
    }
}

#[test]
fn usage_backdrop_is_not_a_tab_stop() {
    for key in ["tab", "shift+tab"] {
        let mut app = headless(Root::of::<EntryFixture>(), DESKTOP);
        app.wait_for("text:/new").expect("origin mounted");
        app.press("role:button[Usage]").expect("footer entry");
        app.wait_for("text:/usage").expect("usage opens");
        app.press_key(key).expect("move focus");
        app.press_key("Return").expect("activate");
        assert!(
            app.screen().shows("/usage"),
            "{key} + Return dismissed Usage"
        );
    }
}

#[component]
fn EntryFixture() -> impl IntoElement {
    use t3_ui::{
        keys::bindings::bindings_host,
        screens::sidebar::chrome::{ChromeFooterSlots, sidebar_chrome_footer},
    };
    theme::install(&theme::ThemeChoice::default());
    let nav = Navigator::new(Route::NewThread);
    provide_context(nav);
    let keys = usage_bindings(nav);
    let spawner = usage_spawner();
    let platform = FakeEnvironment::new("unpaired", spawner.clone()).platform();
    let client = ClientRuntime::new(
        platform,
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        spawner,
    );
    view()
        .flex_1()
        .child(bindings_host(keys))
        .child(sidebar_chrome_footer(
            false.into(),
            Route::NewThread.into(),
            ChromeFooterSlots::default(),
        ))
        .child(when(
            move || nav.top() == Route::Usage,
            move || usage::screen_for(&client),
        ))
        .child(text(move || nav.top().path()))
}

fn usage_bindings(nav: Navigator) -> t3_ui::keys::bindings::Keybindings {
    use t3_ui::{
        keys::bindings::{Keybindings, install_shell_commands},
        state::panels::Panels,
    };
    let panels = Panels::new();
    provide_context(panels);
    use t3_client::{
        connection::{ConnectionState, Phase},
        types::EnvironmentId,
        view_logic::shell::keybindings::compile_config,
    };
    use t3_ui::runtime::backend::EnvironmentEntry;
    let id = EnvironmentId("keybinding-host".into());
    let store = ClientStore::default();
    let session = store.begin_session(id.clone());
    let mut config: t3_contracts::server::ServerConfig = serde_json::from_str(
        include_str!("../../../../fixtures/samples/ServerConfig.jsonl")
            .lines()
            .next()
            .expect("config fixture"),
    )
    .expect("config");
    config.environment.environment_id = id.clone();
    config.keybindings.0 = compile_config(&[
        serde_json::from_value(
            json!({"key":"mod+u","command":"navigation.back","when":"usagePageOpen"}),
        )
        .expect("back chord"),
        serde_json::from_value(
            json!({"key":"mod+u","command":"usage.open","when":"!usagePageOpen"}),
        )
        .expect("open chord"),
        serde_json::from_value(
            json!({"key":"z","command":"workspace.focusNext","when":"!editableFocus"}),
        )
        .expect("focus-sensitive chord"),
    ]);
    assert!(store.set_config(&id, session, config));
    let keys = Keybindings::attach(
        store,
        signal(vec![EnvironmentEntry {
            id: id.clone(),
            label: "Keybinding host".into(),
            routes: vec![],
            damaged: false,
            state: ConnectionState {
                phase: Phase::Connected,
                ..Default::default()
            },
        }]),
        signal(Some(id)),
    );
    install_shell_commands(keys, panels, nav);
    provide_context(keys);
    keys
}

#[component]
fn NearLimitsFixture() -> impl IntoElement {
    theme::install(&theme::ThemeChoice::default());
    provide_context(Navigator::new(Route::Usage));
    let spawner = usage_spawner();
    let server = FakeEnvironment::new("limits", spawner.clone());
    server.platform().fake.advance(1_781_913_600_000);
    server.edit_config(|config| {
        config["usageLimitSources"] = json!([{"id":"hub","kind":"cliproxy","label":"Accounts","checkedAt":"2026-06-20T00:00:00Z","accounts":[
            {"id":"near","driver":"codex","usageLimits":{"checkedAt":"2026-06-20T00:00:00Z","windows":[
                {"id":"week","kind":"weekly","label":"Weekly plan","usedPercent":97.5,"resetsAt":"2026-06-21T00:00:00Z","windowDurationMins":10080}
            ]}},
            {"id":"exhausted","driver":"codex","usageLimits":{"checkedAt":"2026-06-20T00:00:00Z","resetCredits":{"availableCount":1},"windows":[
                {"id":"week","kind":"weekly","label":"Weekly plan","usedPercent":105,"resetsAt":"2026-06-20T02:10:00Z","windowDurationMins":10080}
            ]}}
        ]}]);
    });
    let client = ClientRuntime::new(
        server.platform(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let pairing = client.pair(server.pairing());
    spawner(
        async move {
            pairing.await.expect("pair usage server");
        }
        .boxed_local(),
    );
    view().flex_1().child(usage::screen_for(&client))
}

#[test]
fn quota_accounts_round_and_clamp_like_the_web_and_show_their_resets() {
    for window in [DESKTOP, PHONE] {
        let mut app = headless(Root::of::<NearLimitsFixture>(), window);
        app.wait_for("Weekly plan").expect("pooled limits");
        app.wait_for("text:3%")
            .expect("97.5% used rounds to 3% left");
        app.wait_for("text:0%").expect("over 100% clamps to zero");
        app.press("role:button[near]").expect("inspect near limit");
        app.wait_for("resets in 1d 0h").expect("weekly reset");
        app.press("role:button[exhausted]")
            .expect("inspect exhausted limit");
        app.wait_for("resets in 2h 10m")
            .expect("exhausted account reset");
        assert!(
            app.screen()
                .accessibility_state("role:button[Use reset]")
                .expect("reset control")
                .disabled
        );
    }
}

#[test]
fn price_destinations_can_change_inside_the_editor() {
    let mut app = mixed(DESKTOP);
    app.wait_for("Both machines paired").expect("paired");
    app.press("Cost").expect("read both reports");
    app.wait_for("Fake host: This environment could not report usage.")
        .expect("reports settled");
    app.press("role:button[All environments]")
        .expect("usage scope menu");
    app.press("Model prices").expect("price dialog");
    app.press("role:button[Apply to]")
        .expect("price destinations");
    app.press("text:Fake host >> nth=0")
        .expect("exclude the first paired environment from the price draft");
    app.press("label:Add model price").expect("new row");
    app.type_text("label:Model ID", "one-host").expect("model");
    app.type_text("label:Input", "1.25").expect("input rate");
    app.type_text("label:Output", "2").expect("output rate");
    app.press("role:button[Save]").expect("save price");
    app.wait_for("Fake host: Saved").expect("price saved");
    app.press_key("ctrl+shift+j").expect("check destinations");
    app.wait_for("Price written only to Work")
        .expect("write stays scoped");
    app.press_key("ctrl+shift+o")
        .expect("inspect refresh calls");
    assert!(app.screen().shows("Only Work refreshed rates and summary"));
}

fn open_prices(app: &mut Headless) {
    app.press("role:button[All environments]")
        .expect("open usage menu");
    app.press("Model prices").expect("open model prices");
    app.wait_for("Custom model prices")
        .expect("price dialog mounted");
}

#[test]
fn usage_shortcuts_leave_letters_in_focused_price_fields() {
    let mut app = start(DESKTOP);
    app.wait_for("Weekly plan").expect("connected");
    app.press_key("ctrl+shift+r").expect("enable alias field");
    app.wait_for("Capabilities refreshed")
        .expect("alias support");
    open_prices(&mut app);
    app.press("label:Add model price").expect("new row");
    app.type_text("label:Model ID", "lo")
        .expect("begin model id");
    app.press_key("c").expect("type c in model id");
    app.type_text("label:Model ID", "al-mode")
        .expect("continue model id");
    app.press_key("l").expect("type l in model id");
    assert_eq!(
        app.screen().input_text("label:Model ID"),
        Ok(Some("local-model"))
    );
    app.type_text("label:Map to", "g")
        .expect("begin model alias");
    app.press_key("t").expect("type t in alias");
    assert_eq!(app.screen().input_text("label:Map to"), Ok(Some("gt")));
}

#[test]
fn text_fields_report_editable_focus_to_shared_keybindings() {
    let mut app = start(DESKTOP);
    app.wait_for("Weekly plan").expect("connected");
    open_prices(&mut app);
    app.press("label:Add model price").expect("new row");
    app.type_text("label:Model ID", "a")
        .expect("focus text field");
    app.press_key("z")
        .expect("type a key with a focus-sensitive binding");
    assert_eq!(app.screen().input_text("label:Model ID"), Ok(Some("az")));
}

#[component]
fn ComposerSecretFocusFixture() -> impl IntoElement {
    use t3_client::testing::environment;
    use t3_client::types::{EnvironmentId, ThreadId, ThreadKey};
    use t3_contracts::orchestration_v2::{ProjectedTurnItemVisibility, TurnItemSecretRequest};
    use t3_ui::keys::bindings::keyboard_events;
    use t3_ui::runtime::{Rt, backend::Unavailable, host::Choice};
    use t3_ui::screens::thread::{
        composer::thread_composer, rows::secret_request::secret_request_card,
    };

    theme::install(&Default::default());
    let keys = focus_test_bindings();
    let store = ClientStore::default();
    provide_context(Rt::new(
        store.clone(),
        Rc::new(Unavailable("fixture".into())),
        Choice::Demo,
    ));
    let spawner = usage_spawner();
    let server = FakeEnvironment::new("env", spawner.clone());
    let key = ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("thread-a".into()),
    };
    let at = environment::NOW;
    server.set_shell(environment::shell(&[("thread-a", "Composer thread")]));
    server.set_thread(
        "thread-a",
        environment::projection(
            "thread-a",
            "Composer thread",
            json!([{"id":"request","nodeId":"node","providerTurnId":null,"nativeRequestRef":null,
                "kind":"user_input","status":"pending",
                "responseCapability":{"type":"live","providerSessionId":"session"},
                "createdAt":at,"resolvedAt":null}]),
            json!([{"type":"user_input_request","id":"input-item","threadId":"thread-a","runId":null,
                "nodeId":"node","providerThreadId":null,"providerTurnId":null,"nativeItemRef":null,
                "parentItemId":null,"ordinal":0,"status":"running","title":null,"startedAt":null,
                "completedAt":null,"updatedAt":at,"requestId":"request",
                "questions":[{"id":"scope","header":"Scope","question":"Which scope should change?",
                    "options":[{"label":"Parser only","description":"Touch the parser","value":"parser"}]}]}]),
        ),
    );
    let client = ClientRuntime::new(
        server.platform(),
        store,
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let pairing = client.pair(server.pairing());
    let opening = client.clone();
    let thread = key.clone();
    spawner(
        async move {
            pairing.await.expect("pair composer server");
            opening.open_thread(&thread);
        }
        .boxed_local(),
    );
    let secret: TurnItemSecretRequest = serde_json::from_value(json!({
        "id":"secret","threadId":"thread-a","runId":null,"nodeId":null,
        "providerThreadId":null,"providerTurnId":null,"nativeItemRef":null,"parentItemId":null,
        "ordinal":1,"status":"waiting","title":null,"startedAt":at,"completedAt":null,
        "updatedAt":at,"label":"API key","reason":"Needed for the fixture","secretStatus":"pending"
    }))
    .expect("secret request");
    keyboard_events(
        keys,
        view()
            .child(secret_request_card(
                key.environment.clone(),
                Rc::new(secret),
                &ProjectedTurnItemVisibility::Local,
                None,
                Vec::new,
            ))
            .child(thread_composer(client, key)),
    )
}

fn focus_test_bindings() -> t3_ui::keys::bindings::Keybindings {
    use t3_ui::keys::bindings::Scope;
    let nav = Navigator::new(Route::Home);
    provide_context(nav);
    let keys = usage_bindings(nav);
    keys.register(Scope::default().command("workspace.focusNext", |event| {
        event.claim();
        true
    }));
    keys
}

fn composer_secret_focus() -> Headless {
    let mut app = headless(Root::of::<ComposerSecretFocusFixture>(), DESKTOP);
    app.wait_for("Which scope should change?")
        .expect("pending composer question");
    app
}

#[test]
fn editable_focus_composer_to_secret_keeps_digit_and_shortcut_letter() {
    let mut app = composer_secret_focus();
    app.type_text("id:composer-editor", "")
        .expect("focus composer");
    app.type_text("label:API key", "sk-")
        .expect("focus secret field");
    app.press_key("1")
        .expect("type question digit in secret field");
    app.press_key("z")
        .expect("type shortcut letter in secret field");
    assert_eq!(app.screen().input_text("label:API key"), Ok(Some("sk-1z")));
}

#[test]
fn editable_focus_secret_to_composer_and_back() {
    let mut app = composer_secret_focus();
    app.type_text("label:API key", "sk-")
        .expect("focus secret field");
    app.type_text("id:composer-editor", "")
        .expect("focus composer");
    app.press_key("z")
        .expect("type shortcut letter in composer");
    assert_eq!(app.screen().input_text("id:composer-editor"), Ok(Some("z")));
    app.type_text("label:API key", "")
        .expect("return to secret field");
    app.press_key("1")
        .expect("type question digit in secret field");
    assert_eq!(app.screen().input_text("label:API key"), Ok(Some("sk-1")));
}

#[component]
fn EditableBoundaryFixture() -> impl IntoElement {
    use t3_ui::keys::bindings::keyboard_events;
    use t3_ui::ui::input::{InputSize, text_field};

    theme::install(&Default::default());
    let keys = focus_test_bindings();
    let boundary = element_ref();
    let editor = element_ref();
    let show_first = signal(true);
    keys.context.focus_within(boundary, "editableFocus");
    keyboard_events(
        keys,
        view()
            .child(
                view()
                    .element_ref(&boundary)
                    .child(when(
                        move || show_first.get(),
                        move || {
                            text_field(
                                signal(String::new()),
                                "".into(),
                                "First field".into(),
                                InputSize::Default,
                                move || editor.focus(),
                            )
                        },
                    ))
                    .child(
                        nsh_base::input()
                            .element_ref(&editor)
                            .test_id("editor")
                            .on_focus(move || show_first.set(false)),
                    ),
            )
            .child(text_field(
                signal(String::new()),
                "".into(),
                "Second field".into(),
                InputSize::Default,
                || {},
            )),
    )
}

fn editable_boundary() -> Headless {
    let mut app = headless(Root::of::<EditableBoundaryFixture>(), DESKTOP);
    app.first_render().expect("editable boundary mounted");
    app
}

#[test]
fn editable_focus_unmounting_focused_field_keeps_containing_editor_claim() {
    let mut app = editable_boundary();
    app.type_text("label:First field", "a")
        .expect("focus first field");
    app.submit("label:First field")
        .expect("remove field and focus editor in one step");
    assert_eq!(app.screen().input_text("label:First field"), Ok(None));
    app.press_key("z").expect("type shortcut letter in editor");
    assert_eq!(app.screen().input_text("id:editor"), Ok(Some("z")));
}

#[test]
fn editable_focus_moves_between_two_mounted_fields() {
    let mut app = editable_boundary();
    app.type_text("label:First field", "a")
        .expect("focus first field");
    app.type_text("label:Second field", "b")
        .expect("focus second field");
    app.press_key("z")
        .expect("type shortcut letter in second field");
    assert_eq!(
        app.screen().input_text("label:Second field"),
        Ok(Some("bz"))
    );
}

#[test]
fn navigation_back_leaves_usage_in_place_while_a_child_dialog_is_open() {
    let mut app = start(DESKTOP);
    app.wait_for("Weekly plan").expect("connected");
    open_prices(&mut app);
    app.press_key("ctrl+u").expect("configured back chord");
    assert!(app.screen().shows("Custom model prices"));
    assert!(app.screen().shows("/usage"));
    app.press_key("Escape").expect("close price dialog");
    app.wait_for_gone("Custom model prices", std::time::Duration::from_secs(5))
        .expect("child closed");
    app.press_key("c").expect("usage shortcuts resume");
    app.wait_for("fixture-model").expect("cost report");
    app.press("fixture-model").expect("open model detail");
    app.wait_for("Tokens by type").expect("model detail");
    app.press_key("ctrl+u").expect("back over model detail");
    assert!(app.screen().shows("Tokens by type"));
    assert!(app.screen().shows("/usage"));
}

#[test]
fn navigation_back_keeps_an_in_flight_price_save_alive() {
    let mut app = headless(Root::of::<BusyUsageFixture>(), DESKTOP);
    app.wait_for("Weekly plan").expect("connected");
    open_prices(&mut app);
    app.press("label:Add model price").expect("new row");
    app.type_text("label:Model ID", "local-model")
        .expect("model");
    app.type_text("label:Input", "0.5").expect("input rate");
    app.type_text("label:Output", "2").expect("output rate");
    app.press("role:button[Save]").expect("start save");
    app.press_key("Escape").expect("escape while saving");
    app.press_key("ctrl+u")
        .expect("configured back while saving");
    assert!(app.screen().shows("Custom model prices"));
    assert!(app.screen().shows("/usage"));
    app.press_key("ctrl+shift+d").expect("finish pending write");
    app.wait_for("Fake host: Saved").expect("save survives");
}

#[test]
fn opening_settings_removes_usage_from_the_compact_stack() {
    let mut app = start(PHONE);
    app.wait_for("Weekly plan").expect("usage mounted");
    app.press_key("ctrl+shift+s").expect("open Settings");
    app.wait_for("/settings/general").expect("settings route");
    app.press_key("c").expect("type c while Settings is open");
    app.press_key("ctrl+shift+c").expect("inspect usage calls");
    assert!(app.screen().shows("No background summary"));
    assert_eq!(app.screen().count("role:dialog[Usage]"), Ok(0));
}

#[test]
fn refreshing_limits_updates_the_countdown_without_a_config_change() {
    let mut app = start(DESKTOP);
    app.wait_for("Weekly plan").expect("connected");
    app.press("role:button[personal]").expect("expand limit");
    app.wait_for("resets in 1d 0h").expect("initial clock");
    app.press_key("ctrl+shift+a")
        .expect("advance clock two hours");
    app.press("label:Refresh limits").expect("refresh limits");
    app.wait_for("resets in 22h 0m").expect("updated countdown");
}

#[test]
fn a_failed_manual_refresh_reports_the_error_beside_the_previous_totals() {
    for rolls_window in [false, true] {
        let mut app = start(DESKTOP);
        app.wait_for("Weekly plan").expect("connected");
        app.press("Cost").expect("request cost");
        app.wait_for("$3.50").expect("initial cost");
        if rolls_window {
            app.press_key("ctrl+shift+y")
                .expect("advance the report window");
        }
        app.press("label:Refresh usage").expect("refresh usage");
        app.wait_for("This environment could not report usage.")
            .expect("refresh failed");
        assert!(
            app.screen().shows("$3.50"),
            "the answered figures remain visible"
        );
        assert!(app.screen().shows("Showing saved totals."));
    }
}

#[test]
fn usage_hides_session_only_providers() {
    let mut app = start(DESKTOP);
    app.wait_for("Weekly plan").expect("connected");
    app.press("Cost").expect("cost report");
    app.wait_for("1,236 sessions · API estimate")
        .expect("both providers contribute sessions");
    assert!(!app.screen().shows("Claude Code · 2 sessions"));
    app.hover("label:Daily cost").expect("inspect chart");
    app.wait_for("Codex · $0.00").expect("chart breakdown");
    assert!(!app.screen().shows("Claude Code · $0.00"));
}

#[test]
fn usage_sorts_cost_ties_by_tokens() {
    let mut app = start(DESKTOP);
    app.wait_for("Weekly plan").expect("connected");
    app.press("Cost").expect("cost report");
    app.wait_for("z-more").expect("unpriced models");
    let screen = app.screen().texts().join(" | ");
    let more = screen.find("z-more").expect("higher-token model");
    let fewer = screen.find("a-fewer").expect("lower-token model");
    assert!(
        more < fewer,
        "cost ties should show higher-token models first"
    );
}

#[test]
fn changed_prices_and_aliases_rescan_only_the_affected_environment() {
    let mut app = mixed(DESKTOP);
    app.wait_for("Both machines paired").expect("paired");
    app.press("Cost").expect("read both reports");
    app.wait_for("Fake host: This environment could not report usage.")
        .expect("reports settled");
    app.press_key("ctrl+shift+o")
        .expect("inspect initial reads");
    assert!(app.screen().shows("Home 2, Work 2, no rates refreshed"));
    for expected in [
        "Home 4, Work 2, no rates refreshed",
        "Home 6, Work 2, no rates refreshed",
        "Home 6, Work 2, no rates refreshed",
    ] {
        app.press_key("ctrl+shift+p")
            .expect("publish settings snapshot");
        app.press_key("ctrl+shift+o")
            .expect("inspect updated reads");
        assert!(
            app.screen().shows(expected),
            "expected {expected}, screen: {:?}",
            app.screen().texts()
        );
    }
}

#[test]
fn clearing_mixed_cells_writes_empty_alias_and_optional_rates() {
    let mut app = mixed(DESKTOP);
    app.wait_for("Both machines paired").expect("paired");
    app.press_key("ctrl+shift+r")
        .expect("enable aliases on Work");
    app.wait_for("Work upgraded").expect("alias capability");
    open_prices(&mut app);
    app.press("role:button[mapped]").expect("edit alias");
    app.type_text("label:Map to", "x")
        .expect("edit mixed alias");
    app.press_key("Backspace").expect("clear mixed alias");
    app.press("role:button[Save]").expect("save cleared alias");
    app.wait_for("role:button[cached]")
        .expect("save closes row");
    app.press("role:button[cached]").expect("edit cache prices");
    for selector in ["label:Cache read", "label:Cache write"] {
        app.type_text(selector, "9").expect("edit mixed rate");
        app.press_key("Backspace").expect("clear mixed rate");
    }
    app.press("role:button[Save]").expect("save cleared rates");
    app.wait_for("role:button[cached]")
        .expect("save closes row");
    app.press_key("ctrl+shift+m").expect("inspect mutations");
    app.wait_for("Mixed alias and both optional rates cleared")
        .expect("exact patches");
}

fn claude_provider_with_reset_credit() -> serde_json::Value {
    json!([{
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
            "windows": [{
                "id": "five_hour",
                "kind": "session",
                "label": "Session",
                "usedPercent": 100,
                "resetsAt": "2026-06-20T05:00:00Z",
                "windowDurationMins": 300
            }],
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
    }])
}

#[component]
fn ResetCreditUsageFixture() -> impl IntoElement {
    build_reset_credit_usage_fixture(true)
}

#[component]
fn ReadOnlyResetCreditUsageFixture() -> impl IntoElement {
    build_reset_credit_usage_fixture(false)
}

fn build_reset_credit_usage_fixture(can_manage: bool) -> impl IntoElement {
    theme::install(&theme::ThemeChoice::default());
    let nav = Navigator::new(Route::Usage);
    provide_context(nav);
    let spawner = usage_spawner();
    let server = FakeEnvironment::new("credits-env", spawner.clone());
    server.platform().fake.advance(1_781_913_600_000);
    if can_manage {
        server.set_permissions(&["orchestration:read", "diagnostics:read", "providers:manage"]);
    } else {
        server.set_permissions(&["orchestration:read", "diagnostics:read"]);
    }
    server.edit_config(|config| {
        config["providers"] = claude_provider_with_reset_credit();
    });
    server.register("provider.consumeResetCredit", CallKind::Unary);
    let inflight = stored(Some(server.defer_reply("provider.consumeResetCredit")));
    server.reply(
        "provider.consumeResetCredit",
        Ok(json!({"outcome": "reset"})),
    );

    let client = ClientRuntime::new(
        server.platform(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let pairing = client.pair(server.pairing());
    spawner(
        async move {
            pairing.await.expect("pair credits server");
        }
        .boxed_local(),
    );

    let status = signal(String::new());
    let reconnect_client = client.clone();
    let reconnect_spawn = spawner.clone();
    on_key("ctrl+shift+k", move |_| {
        let env = t3_client::types::EnvironmentId("credits-env".into());
        let op = reconnect_client.reconnect(&env);
        reconnect_spawn(
            async move {
                let _ = op.await;
                status.set("Reconnected".into());
            }
            .boxed_local(),
        );
    });
    let drop_server = server.clone();
    on_key("ctrl+shift+x", move |_| {
        let _ = inflight.replace(None);
        drop_server.disconnect_sockets();
        status.set("Dropped".into());
    });
    let inspect_server = server.clone();
    on_key("ctrl+shift+q", move |_| {
        let count = inspect_server.calls("provider.consumeResetCredit").len();
        status.set(format!("Redeem calls: {count}"));
    });

    t3_ui::ui::toast::toast_provider(
        view()
            .flex_1()
            .child(text(move || status.get()))
            .child(usage::screen_for(&client)),
        t3_ui::ui::toast::Position::TopRight,
    )
}

#[test]
fn reset_credit_redemption_confirms_handles_session_change_and_delivery_unknown() {
    let mut sets = t3_ui::registries();
    let mut fixtures = Registry::new();
    fixtures.register::<ResetCreditUsageFixture>();
    sets.push(fixtures);
    let config = EngineConfig {
        ui_sets: sets,
        clock: nsh_engine::Clock::manual(std::time::UNIX_EPOCH),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        ..EngineConfig::new(Root::of::<ResetCreditUsageFixture>())
    };
    let mut app = Headless::start(config).expect("start reset credit usage");
    app.wait_for("Session").expect("session limits");
    app.press("role:button[Account AE]")
        .expect("expand claude account");
    app.wait_for("role:button[Use]").expect("use reset button");

    // 1. Open confirmation dialog, reconnect before confirming -> SessionChanged, zero RPCs.
    app.press("role:button[Use]").expect("open confirm");
    app.wait_for("Use a reset credit?").expect("confirm title");
    app.press_key("ctrl+shift+k").expect("reconnect");
    app.wait_for("Reconnected").expect("reconnected");
    app.press("role:button[Use credit]").expect("confirm stale");
    app.wait_for("Connection or selection changed. Review and try again.")
        .expect("session changed toast");
    app.press_key("ctrl+shift+q").expect("check calls");
    app.wait_for("Redeem calls: 0").expect("zero rpcs");

    // 2. Confirm with reply lost mid-flight -> DeliveryUnknown, never retried after reconnect.
    app.press("role:button[Use]").expect("open confirm 2");
    app.wait_for("Use a reset credit?")
        .expect("confirm title 2");
    app.press("role:button[Use credit]").expect("send redeem");
    app.press_key("ctrl+shift+x").expect("drop mid-flight");
    app.wait_for("Connection lost. The change may not have applied.")
        .expect("delivery unknown toast");
    app.press_key("ctrl+shift+k").expect("reconnect after drop");
    app.wait_for("Reconnected").expect("reconnected 2");
    app.press_key("ctrl+shift+q").expect("check calls 2");
    app.wait_for("Redeem calls: 1")
        .expect("no automatic retry after DeliveryUnknown");

    // 3. Fresh confirmation succeeds and displays outcome copy.
    app.press("role:button[Use]").expect("open confirm 3");
    app.wait_for("Use a reset credit?")
        .expect("confirm title 3");
    app.press("role:button[Use credit]")
        .expect("confirm redeem");
    app.wait_for("Reset applied. Your windows have cleared.")
        .expect("outcome copy");
    app.press_key("ctrl+shift+q").expect("check calls 3");
    app.wait_for("Redeem calls: 2").expect("two total rpcs");
}

#[test]
fn reset_credit_button_is_disabled_without_providers_manage() {
    let mut sets = t3_ui::registries();
    let mut fixtures = Registry::new();
    fixtures.register::<ReadOnlyResetCreditUsageFixture>();
    sets.push(fixtures);
    let config = EngineConfig {
        ui_sets: sets,
        clock: nsh_engine::Clock::manual(std::time::UNIX_EPOCH),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        ..EngineConfig::new(Root::of::<ReadOnlyResetCreditUsageFixture>())
    };
    let mut app = Headless::start(config).expect("start read-only reset credit usage");
    app.wait_for("Session").expect("session limits");
    app.press("role:button[Account AE]")
        .expect("expand claude account");
    app.wait_for("role:button[Use]").expect("use reset button");
    assert!(
        app.screen()
            .accessibility_state("role:button[Use]")
            .expect("button state")
            .disabled
    );
}

#[component]
fn UnmountResetCreditUsageFixture() -> impl IntoElement {
    theme::install(&theme::ThemeChoice::default());
    let nav = Navigator::new(Route::Home);
    provide_context(nav);
    nav.open(Route::Usage);
    let spawner = usage_spawner();
    let server = FakeEnvironment::new("credits-env", spawner.clone());
    server.platform().fake.advance(1_781_913_600_000);
    server.set_permissions(&["orchestration:read", "diagnostics:read", "providers:manage"]);
    server.edit_config(|config| {
        config["providers"] = claude_provider_with_reset_credit();
    });
    server.register("provider.consumeResetCredit", CallKind::Unary);
    let deferred = stored(Some(server.defer_reply("provider.consumeResetCredit")));

    let client = ClientRuntime::new(
        server.platform(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let pairing = client.pair(server.pairing());
    spawner(
        async move {
            pairing.await.expect("pair unmount credits server");
        }
        .boxed_local(),
    );

    let status = signal(String::new());
    let inspect_client = client.clone();
    let inspect_server = server.clone();
    on_key("ctrl+shift+i", move |_| {
        let canceled = deferred.with(|slot| slot.as_ref().is_none_or(|tx| tx.is_canceled()));
        let busy = inspect_client.is_reset_credit_busy();
        let calls = inspect_server.calls("provider.consumeResetCredit").len();
        status.set(format!("canceled={canceled} busy={busy} calls={calls}"));
    });
    on_key("ctrl+shift+r", move |_| {
        if let Some(tx) = deferred.replace(None) {
            let _ = tx.send(Ok(json!({"outcome": "reset"})));
            status.set("Resolved".into());
        }
    });
    on_key("ctrl+shift+o", move |_| {
        nav.open(Route::Usage);
    });

    t3_ui::ui::toast::toast_provider(
        view()
            .flex_1()
            .child(text(move || status.get()))
            .child(when(
                move || nav.top() == Route::Usage,
                move || usage::screen_for(&client),
            )),
        t3_ui::ui::toast::Position::TopRight,
    )
}

#[test]
fn leaving_usage_screen_during_redemption_does_not_cancel_in_flight_rpc() {
    let mut sets = t3_ui::registries();
    let mut fixtures = Registry::new();
    fixtures.register::<UnmountResetCreditUsageFixture>();
    sets.push(fixtures);
    let config = EngineConfig {
        ui_sets: sets,
        clock: nsh_engine::Clock::manual(std::time::UNIX_EPOCH),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        ..EngineConfig::new(Root::of::<UnmountResetCreditUsageFixture>())
    };
    let mut app = Headless::start(config).expect("start unmount reset fixture");
    app.wait_for("Session").expect("session limits");
    app.press("role:button[Account AE]")
        .expect("expand claude account");
    app.wait_for("role:button[Use]").expect("use reset button");
    app.press("role:button[Use]").expect("open confirm");
    app.wait_for("Use a reset credit?").expect("confirm title");
    app.press("role:button[Use credit]").expect("start redeem");
    app.wait_for("Using…").expect("busy label");

    // Leave the Usage modal mid-redemption (unmounts Usage screen and drops its TaskOwner).
    app.press("role:button[Close]").expect("close usage modal");
    app.press_key("ctrl+shift+i").expect("inspect after close");
    app.wait_for("canceled=false busy=true calls=1")
        .expect("U1: closing Usage screen must NOT cancel the in-flight RPC");

    // Re-opening Usage while still in flight still reflects busy state.
    app.press_key("ctrl+shift+o").expect("reopen usage");
    app.wait_for("Session").expect("session limits reopened");
    app.press("role:button[Account AE]")
        .expect("expand claude account reopened");
    app.wait_for("Using…").expect("still busy after reopen");

    // Completing the RPC clears busy without sending any duplicate call, and the reopened Usage
    // screen flips its button from "Using…" back to "Use" via `reset_credit_changes` (Z07).
    app.press_key("ctrl+shift+r").expect("resolve deferred");
    app.wait_for("Resolved").expect("resolved");
    app.wait_for("role:button[Use]").expect(
        "Z07: reopened Usage screen must clear Using… back to Use via reset_credit_changes",
    );
    app.press_key("ctrl+shift+i")
        .expect("inspect after resolve");
    app.wait_for("canceled=true busy=false calls=1")
        .expect("completed cleanly with 1 total RPC");
}

#[test]
fn usage_confirm_refuses_when_metric_switches_away_from_limits() {
    let mut sets = t3_ui::registries();
    let mut fixtures = Registry::new();
    fixtures.register::<ResetCreditUsageFixture>();
    sets.push(fixtures);
    let config = EngineConfig {
        ui_sets: sets,
        clock: nsh_engine::Clock::manual(std::time::UNIX_EPOCH),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        ..EngineConfig::new(Root::of::<ResetCreditUsageFixture>())
    };
    let mut app = Headless::start(config).expect("start usage metric switch test");
    app.wait_for("Session").expect("session limits");
    app.press("role:button[Account AE]")
        .expect("expand claude account");
    app.wait_for("role:button[Use]").expect("use reset button");
    app.press("role:button[Use]").expect("open confirm");
    app.wait_for("Use a reset credit?").expect("confirm title");

    // Switch metric away from Limits while confirm dialog is open (N18).
    app.press("role:button[Cost]").expect("switch to cost tab");
    app.press("role:button[Use credit]")
        .expect("confirm after switching tab");
    app.wait_for("Connection or selection changed. Review and try again.")
        .expect("N18: still-selected refusal toast");
    app.press_key("ctrl+shift+q").expect("check calls");
    app.wait_for("Redeem calls: 0")
        .expect("N18: zero rpcs sent when no longer on limits");
}

#[component]
fn BusyConfirmDialogFixture() -> impl IntoElement {
    use futures::StreamExt;
    use t3_client::{
        composition::usage::ResetCreditTarget, services::usage::limits::ResetCreditChoice,
        types::EnvironmentId,
    };
    use t3_contracts::{
        base_schemas::TrimmedNonEmptyString,
        provider_instance::ProviderInstanceId,
        provider_usage_limits::{
            ProviderConsumeResetCreditInput, ProviderInstanceConsumeResetCreditInput,
        },
    };
    use t3_ui::screens::composer::banners::{PendingResetCredit, reset_credit_confirm_dialog};

    theme::install(&theme::ThemeChoice::default());
    let spawner = usage_spawner();
    let server = FakeEnvironment::new("busy-env", spawner.clone());
    server.set_permissions(&["orchestration:read", "providers:manage"]);
    server.register("provider.consumeResetCredit", CallKind::Unary);
    let client = ClientRuntime::new(
        server.platform(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let pending = signal(None::<PendingResetCredit>);
    let busy = signal(true);
    let confirms = signal(0usize);
    let pairing = client.pair(server.pairing());
    let bind_client = client.clone();
    spawner(
        async move {
            let mut changes = bind_client.changes();
            pairing.await.expect("pair busy dialog server");
            let env = EnvironmentId("busy-env".into());
            let input = ProviderConsumeResetCreditInput::ProviderInstanceConsumeResetCreditInput(
                ProviderInstanceConsumeResetCreditInput {
                    instance_id: ProviderInstanceId("claude-a".into()),
                    credit_id: Some(Some(TrimmedNonEmptyString("grant-a".into()))),
                },
            );
            let binding = loop {
                if let Ok(binding) = bind_client.bind_reset_credit(&env, input.clone()) {
                    break binding;
                }
                if changes.next().await.is_none() {
                    panic!("client changes ended before busy dialog connected");
                }
            };
            let target = ResetCreditTarget {
                environment_id: env.clone(),
                input: input.clone(),
            };
            pending.set(Some(PendingResetCredit {
                choice: ResetCreditChoice {
                    key: "grant-a".into(),
                    summary: "Session reset".into(),
                    action_label: "Use".into(),
                    confirm_description: "Confirm busy guard".into(),
                    available_count: 1,
                    environment_id: env,
                    input,
                },
                target,
                binding,
            }));
        }
        .boxed_local(),
    );
    let on_confirm: Rc<dyn Fn(PendingResetCredit)> = Rc::new(move |_| {
        confirms.update(|n| *n += 1);
    });
    view()
        .flex_1()
        .child(text(move || format!("Confirms: {}", confirms.get())))
        .child(reset_credit_confirm_dialog(pending, busy, on_confirm))
}

#[test]
fn confirm_dialog_blocks_use_credit_when_busy() {
    let mut sets = t3_ui::registries();
    let mut fixtures = Registry::new();
    fixtures.register::<BusyConfirmDialogFixture>();
    sets.push(fixtures);
    let config = EngineConfig {
        ui_sets: sets,
        clock: nsh_engine::Clock::manual(std::time::UNIX_EPOCH),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        ..EngineConfig::new(Root::of::<BusyConfirmDialogFixture>())
    };
    let mut app = Headless::start(config).expect("start busy confirm fixture");
    app.wait_for("Use a reset credit?").expect("confirm title");
    assert!(
        app.screen()
            .accessibility_state("role:button[Use credit]")
            .expect("confirm button state")
            .disabled,
        "N19: Use credit button must be disabled while busy"
    );
    let _ = app.press("role:button[Use credit]");
    app.wait_for("Confirms: 0")
        .expect("N19: pressing Use credit while busy must not fire on_confirm");
}
