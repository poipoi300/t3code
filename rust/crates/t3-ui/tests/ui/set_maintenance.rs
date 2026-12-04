//! Mounted Maintenance settings over a paired environment.
use crate::support::{DESKTOP, PHONE};
use futures::{FutureExt, StreamExt, future::LocalBoxFuture, stream::LocalBoxStream};
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::json;
use std::{cell::RefCell, collections::VecDeque, rc::Rc};
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    testing::{CallKind, environment::FakeEnvironment},
};
use t3_ui::{
    runtime::{Rt, host::Choice},
    screens::settings::shell,
    state::{
        nav::{Navigator, Route, SettingsPage},
        url::{Location, UrlClient, UrlRequest, UrlSnapshot, UrlState},
    },
    theme,
};

#[derive(Clone, PartialEq, Props)]
struct FixtureProps {
    maintain: bool,
    cleanup: bool,
    labs: bool,
    write: bool,
    run: bool,
    rules: bool,
    database: bool,
    mixed: bool,
    peer_cleanup: bool,
    relay_and_fast_checkout: bool,
    fold_link: bool,
    interval_replies: bool,
}

#[derive(Clone, Copy, PartialEq, Default)]
pub(super) enum Gate {
    #[default]
    Normal,
    NoRules,
    ReadOnly,
    RetentionOnly,
    NoDatabase,
    MixedRetention,
    MixedUnsupported,
    RelayAndFastCheckout,
    FoldLink,
    IntervalReplies,
}

struct TestUrls;

impl UrlClient for TestUrls {
    fn watch(&self) -> LocalBoxStream<'static, UrlSnapshot> {
        futures::stream::pending().boxed_local()
    }

    fn navigate(&self, _: UrlRequest) -> LocalBoxFuture<'static, Result<(), t3_ui::i18n::Text>> {
        async { Ok(()) }.boxed_local()
    }
}

#[component]
fn Fixture(props: FixtureProps) -> impl IntoElement {
    theme::install(&theme::ThemeChoice::default());
    let page = if props.labs {
        SettingsPage::Labs
    } else {
        SettingsPage::Maintenance
    };
    let nav = Navigator::new(Route::Settings(page));
    provide_context(nav);
    if props.fold_link {
        let urls = UrlState::install(
            Location::resolve("/settings/maintenance", None),
            nav,
            Rc::new(TestUrls),
        );
        provide_context(urls);
        on_key("ctrl+shift+k", move |_| {
            urls.accept(
                Location::resolve("/settings/maintenance#storage-cleanup-last-run", None),
                nav,
            );
        });
    }
    let owner = Owner::current();
    let spawner: Spawner = Rc::new(move |future| {
        owner.run(|| {
            spawn(future);
        })
    });
    let server = FakeEnvironment::new("machine", spawner.clone());
    server.set_shell(t3_client::testing::environment::shell(&[]));
    let mut scopes = vec!["orchestration:read"];
    if props.write {
        scopes.push("settings:write");
    }
    if props.maintain {
        scopes.push("environment:maintain");
    }
    server.set_permissions(&scopes);
    let observed = server.clone();
    server.edit_config(|config| {
        config["environment"]["capabilities"]["databaseStorage"] = json!(props.database);
        config["environment"]["capabilities"]["fastWorktreeCheckout"] =
            json!(props.relay_and_fast_checkout);
        config["environment"]["capabilities"]["storageCleanup"] = json!(props.cleanup);
        config["environment"]["capabilities"]["storageCleanupRun"] =
            json!(props.cleanup && props.run);
        config["settings"]["storageCleanup"]["logsAfterDays"] = json!(14);
        config["settings"]["storageCleanup"]["browserArtifactsAfterDays"] = json!(null);
        if !props.rules {
            let rules = &mut config["settings"]["storageCleanup"];
            for key in [
                "logsAfterDays",
                "worktreeAfterDays",
                "worktreeSettledAfterDays",
            ] {
                rules[key] = json!(null);
            }
            for key in ["worktreeOnDelete", "worktreeOnMerge", "worktreeUnchanged"] {
                rules[key] = json!(false);
            }
            config["settings"]["projectSettingsOverrides"] = json!({});
        }
    });
    server.register("server.getDatabaseStorage", CallKind::Stream);
    let database = server.stream_updates("server.getDatabaseStorage");
    let status = |bytes: u64, direct: bool| {
        json!({
            "databaseBytes":8589934592u64, "reclaimableBytes":bytes,
            "incrementalVacuumEnabled":false, "canReclaim":direct,
            "compactCommand":"t3 doctor --reclaim-database-space"
        })
    };
    database
        .unbounded_send(status(2 << 30, true))
        .expect("initial database status");
    for (key, bytes, direct) in [
        ("ctrl+shift+d", 3 << 30, true),
        ("ctrl+shift+h", 0, true),
        ("ctrl+shift+r", 3 << 30, false),
    ] {
        let database = database.clone();
        on_key(key, move |_| {
            database
                .unbounded_send(status(bytes, direct))
                .expect("refresh database status");
        });
    }
    server.register("server.reclaimDatabaseSpace", CallKind::Unary);
    server.reply("server.reclaimDatabaseSpace", Ok(json!(null)));
    server.register("server.getStorageCleanupReport", CallKind::Stream);
    server.stream_snapshot("server.getStorageCleanupReport", vec![json!(null)]);
    server.register("server.runStorageCleanup", CallKind::Unary);
    let mut report = json!({
        "trigger":"manual","startedAt":"2026-11-21T12:00:00Z","finishedAt":"2026-11-21T12:01:00Z",
        "entries":[],"counts":{"removed":0,"kept":0,"failed":0},"omittedCount":0
    });
    if props.fold_link {
        report["entries"] = json!([{
            "kind": "logs", "outcome": "kept", "reason": "Recent log retained.",
            "path": "/logs/recent.log", "threadId": null, "threadTitle": null
        }]);
        report["counts"]["kept"] = json!(1);
    }
    if props.fold_link {
        server.reply("server.runStorageCleanup", Ok(report.clone()));
        report["finishedAt"] = json!("2026-11-21T13:01:00Z");
        report["entries"][0]["reason"] = json!("New report kept the log.");
        report["counts"]["kept"] = json!(2);
    }
    server.reply("server.runStorageCleanup", Ok(report));
    let reply_status = signal(String::new());
    if props.interval_replies {
        script_interval_replies(&server, reply_status);
    }
    let other = FakeEnvironment::at_origin("other", "https://other.test", spawner.clone());
    let mut platform = server.platform();
    if props.mixed {
        other.set_shell(t3_client::testing::environment::shell(&[]));
        other.set_permissions(&scopes);
        other.edit_config(|config| {
            let caps = &mut config["environment"]["capabilities"];
            caps["databaseStorage"] = json!(false);
            caps["storageCleanup"] = json!(props.peer_cleanup);
            caps["storageCleanupRun"] = json!(false);
        });
        for (tag, kind) in [
            ("server.getDatabaseStorage", CallKind::Stream),
            ("server.getStorageCleanupReport", CallKind::Stream),
            ("server.runStorageCleanup", CallKind::Unary),
        ] {
            other.register(tag, kind);
        }
        platform = platform.with_environment(&other);
    }
    let store = ClientStore::default();
    let source = t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web;
    let client = if props.relay_and_fast_checkout {
        server.sign_in(false);
        ClientRuntime::with_relay(
            platform,
            store.clone(),
            source,
            spawner.clone(),
            FakeEnvironment::relay_config(),
        )
    } else {
        ClientRuntime::new(platform, store.clone(), source, spawner.clone())
    };
    let paired = signal(false);
    let pairing_client = client.clone();
    let first = server.pairing();
    let second = props.mixed.then(|| other.pairing());
    spawner(
        async move {
            pairing_client.pair(first).await.expect("pair fixture");
            if let Some(second) = second {
                pairing_client
                    .pair(second)
                    .await
                    .expect("pair other fixture");
            }
            paired.set(true);
        }
        .boxed_local(),
    );
    provide_context(Rt::new(store, Rc::new(client.clone()), Choice::Client));
    let calls = signal(String::new());
    let prefs = client.settings();
    let subscriptions = server.clone();
    on_key("ctrl+shift+s", move |_| {
        let subscriptions_for = |peer: &FakeEnvironment| {
            format!(
                "database={} report={} runs={}",
                !peer.calls("server.getDatabaseStorage").is_empty(),
                !peer.calls("server.getStorageCleanupReport").is_empty(),
                peer.calls("server.runStorageCleanup").len()
            )
        };
        calls.set(format!(
            "first {} other {}",
            subscriptions_for(&subscriptions),
            subscriptions_for(&other)
        ));
    });
    on_key("ctrl+shift+b", move |_| {
        let local = prefs.client_settings();
        calls.set(format!(
            "Local sidebar={} multiline={}",
            local.boring_sidebar_enabled, local.boring_sidebar_multiline_rows
        ));
    });
    on_key("ctrl+shift+u", move |_| {
        calls.set(format!(
            "Reclaims {} cleanups {}",
            server.calls("server.reclaimDatabaseSpace").len(),
            server.calls("server.runStorageCleanup").len()
        ))
    });
    on_key("ctrl+shift+p", move |_| {
        let writes = observed.calls("server.updateSettings");
        if let Some(last) = writes.last() {
            let patch = &last["patch"];
            if patch
                == &json!({"backgroundActivity":{"profile":"performance","overrides":{},"schemaVersion":1}})
            {
                calls.set("Performance preset written".into());
            } else {
                calls.set(patch.to_string());
            }
        } else {
            calls.set("No settings writes".into());
        }
    });
    let content = view()
        .flex_1()
        .child(text(move || calls.get()))
        .child(text(move || reply_status.get()))
        .child(text(
            move || if paired.get() { "Paired fixture" } else { "" },
        ))
        .child(when(
            move || paired.get(),
            move || untracked(|| shell::screen_for(page, &client)),
        ));
    if props.interval_replies {
        t3_ui::ui::toast::toast_provider(content, t3_ui::ui::toast::Position::TopRight)
            .into_element()
    } else {
        content.into_element()
    }
}

fn script_interval_replies(server: &FakeEnvironment, status: Signal<String>) {
    const UPDATE: &str = "server.updateSettings";
    let replies = Rc::new(RefCell::new(
        (0..4)
            .map(|_| server.defer_reply(UPDATE))
            .collect::<VecDeque<_>>(),
    ));
    let mut initial = serde_json::Value::Null;
    server.edit_config(|config| initial = config.clone());
    let config = Rc::new(RefCell::new(initial));
    let updates = server.stream_updates("subscribeServerConfig");
    updates
        .unbounded_send(json!({"version": 1, "type": "snapshot", "config": &*config.borrow()}))
        .expect("initial server config");
    let answered = stored(0_usize);
    for (shortcut, accepted) in [("ctrl+shift+e", true), ("ctrl+shift+f", false)] {
        let (server, config, replies, updates) = (
            server.clone(),
            config.clone(),
            replies.clone(),
            updates.clone(),
        );
        on_key(shortcut, move |_| {
            let index = answered.get();
            let calls = server.calls(UPDATE);
            let patch = calls[index]["patch"]
                .as_object()
                .expect("pending settings patch");
            let reply = replies.borrow_mut().pop_front().expect("scripted reply");
            if accepted {
                let mut config = config.borrow_mut();
                for (key, value) in patch {
                    config["settings"][key] = value.clone();
                }
                reply
                    .send(Ok(config["settings"].clone()))
                    .expect("acknowledge the write");
                updates
                    .unbounded_send(json!({"version": 1, "type": "snapshot", "config": &*config}))
                    .expect("broadcast saved settings");
            } else {
                reply
                    .send(Err(json!({
                        "_tag": "ServerSettingsError", "settingsPath": "/fixture/settings.json",
                        "operation": "write-file", "message": "Disk is read-only",
                    })))
                    .expect("reject the write");
            }
            answered.replace(index + 1);
            status.set(format!("Answered {} settings writes", index + 1));
        });
    }
    let server = server.clone();
    on_key("ctrl+shift+w", move |_| {
        status.set(format!(
            "Observed {} settings writes",
            server.calls(UPDATE).len()
        ));
    });
}

fn start(window: (f32, f32), maintain: bool, cleanup: bool) -> Headless {
    start_page(window, maintain, cleanup, false)
}
pub(super) fn start_page(
    window: (f32, f32),
    maintain: bool,
    cleanup: bool,
    labs: bool,
) -> Headless {
    start_gate(window, maintain, cleanup, labs, Gate::Normal)
}
pub(super) fn start_gate(
    window: (f32, f32),
    maintain: bool,
    cleanup: bool,
    labs: bool,
    gate: Gate,
) -> Headless {
    let mut config = EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(window.0), px(window.1)),
        ..EngineConfig::new(Root::new::<Fixture>(move || FixtureProps {
            maintain,
            cleanup,
            labs,
            write: gate != Gate::ReadOnly,
            run: gate != Gate::RetentionOnly,
            rules: gate != Gate::NoRules,
            database: gate != Gate::NoDatabase,
            mixed: matches!(gate, Gate::MixedRetention | Gate::MixedUnsupported),
            peer_cleanup: gate == Gate::MixedRetention,
            relay_and_fast_checkout: gate == Gate::RelayAndFastCheckout,
            fold_link: gate == Gate::FoldLink,
            interval_replies: gate == Gate::IntervalReplies,
        }))
    };
    config.environment.idiom = if window == PHONE {
        nsh_core::platform::Idiom::Phone
    } else {
        nsh_core::platform::Idiom::Desktop
    };
    config.environment.os = nsh_core::platform::Os::Linux;
    let mut app = Headless::start(config).expect("mounted settings route");
    app.wait_for("Paired fixture")
        .expect("writable fixture is paired");
    app
}

pub(super) fn has_control(app: &Headless, selector: &str) -> bool {
    app.screen()
        .matches(selector)
        .expect("valid control selector")
}

fn reclaim(window: (f32, f32)) {
    let mut app = start(window, true, true);
    app.wait_for("role:button[Reclaim]")
        .expect("database recommends reclaim");
    app.press("role:button[Reclaim]").expect("open warning");
    app.wait_for("Restart and reclaim").expect("confirmation");
    app.press("role:button[Cancel]").expect("cancel restart");
    app.press_key("ctrl+shift+u").expect("observe environment");
    app.wait_for("Reclaims 0 cleanups 0")
        .expect("cancel sends nothing");
    app.press("role:button[Reclaim]").expect("reopen warning");
    app.press("role:button[Restart and reclaim]")
        .expect("confirm restart");
    app.wait_for("Restarting…").expect("pending restart");
    app.press_key("ctrl+shift+u").expect("observe environment");
    app.wait_for("Reclaims 1 cleanups 0").expect("one reclaim");
    app.press("role:button[Delete now]")
        .expect("manual cleanup");
    app.settle();
    app.press_key("ctrl+shift+u").expect("observe cleanup");
    app.wait_for("Reclaims 1 cleanups 1").expect("one cleanup");
}
#[test]
fn status_update_preserves_the_open_reclaim_confirmation() {
    for window in [DESKTOP, PHONE] {
        let mut app = start(window, true, true);
        app.wait_for("role:button[Reclaim]")
            .expect("initial storage status");
        app.press("role:button[Reclaim]")
            .expect("open confirmation");
        app.wait_for("role:button[Restart and reclaim]")
            .expect("confirmation");
        app.press_key("ctrl+shift+d").expect("update status");
        app.wait_for("3.0 GiB on Fake host")
            .expect("updated storage row");
        assert!(has_control(&app, "role:button[Restart and reclaim]"));
        app.press("role:button[Cancel]")
            .expect("cancel updated confirmation");
        app.press_key("ctrl+shift+u").expect("read calls");
        app.wait_for("Reclaims 0 cleanups 0")
            .expect("no reclaim on update");
    }
}
#[test]
fn reclaim_eligibility_returning_requires_a_new_confirmation() {
    for window in [DESKTOP, PHONE] {
        let mut app = start(window, true, true);
        for key in ["ctrl+shift+h", "ctrl+shift+r"] {
            app.wait_for("role:button[Reclaim]")
                .expect("reclaim available");
            app.press("role:button[Reclaim]").expect("open warning");
            app.wait_for("role:button[Restart and reclaim]")
                .expect("warning visible");
            app.press_key(key).expect("withdraw direct reclaim");
            app.wait_for_gone("role:button[Reclaim]", std::time::Duration::from_secs(5))
                .expect("reclaim unavailable");
            app.press_key("ctrl+shift+d")
                .expect("restore direct reclaim");
            app.wait_for("role:button[Reclaim]")
                .expect("reclaim available again");
            assert!(!has_control(&app, "role:button[Restart and reclaim]"));
        }
    }
}
#[test]
fn desktop_reclaim_confirmation_and_cleanup() {
    reclaim(DESKTOP);
}
#[test]
fn phone_reclaim_confirmation_and_cleanup() {
    reclaim(PHONE);
}
#[test]
fn maintenance_permission_and_storage_capabilities_are_independent() {
    for window in [DESKTOP, PHONE] {
        let mut restricted = start(window, false, true);
        restricted
            .wait_for("role:button[Copy command]")
            .expect("offline command");
        assert!(!has_control(&restricted, "role:button[Reclaim]"));
        assert!(has_control(&restricted, "role:button[Delete now]"));
        observe_storage(
            &mut restricted,
            "first database=true report=true runs=0 other database=false report=false runs=0",
        );

        let mut no_database = start_gate(window, true, true, false, Gate::NoDatabase);
        no_database
            .wait_for("role:button[Delete now]")
            .expect("cleanup advertised");
        assert!(!has_control(&no_database, "role:button[Reclaim]"));
        assert!(!has_control(&no_database, "role:button[Copy command]"));
        observe_storage(
            &mut no_database,
            "first database=false report=true runs=0 other database=false report=false runs=0",
        );

        let mut no_cleanup = start(window, true, false);
        no_cleanup
            .wait_for("role:button[Reclaim]")
            .expect("database advertised");
        assert!(!has_control(&no_cleanup, "role:button[Delete now]"));
        observe_storage(
            &mut no_cleanup,
            "first database=true report=false runs=0 other database=false report=false runs=0",
        );
    }
}

fn observe_storage(app: &mut Headless, expected: &str) {
    app.settle();
    app.press_key("ctrl+shift+s")
        .expect("observe storage requests");
    app.wait_for(expected)
        .expect("per-environment storage requests");
}

#[test]
fn mixed_environment_capabilities_limit_subscriptions_and_cleanup_targets() {
    for window in [DESKTOP, PHONE] {
        let mut app = start_gate(window, true, true, false, Gate::MixedRetention);
        app.wait_for("role:button[Reclaim]")
            .expect("first database notice");
        app.press("role:button[Delete now]")
            .expect("run only on supported environment");
        observe_storage(
            &mut app,
            "first database=true report=true runs=1 other database=false report=false runs=0",
        );

        let mut app = start_gate(window, true, true, false, Gate::MixedUnsupported);
        app.wait_for("role:button[Reclaim]")
            .expect("first database notice");
        assert!(!has_control(&app, "role:button[Delete now]"));
        observe_storage(
            &mut app,
            "first database=true report=false runs=0 other database=false report=false runs=0",
        );
    }
}

#[test]
fn retention_requires_a_committed_first_age_and_background_presets_write_scoped_settings() {
    for window in [DESKTOP, PHONE] {
        let mut app = start(window, true, true);
        app.wait_for("role:button[Reclaim]")
            .expect("paired environment");
        app.press("role:switch[Delete old browser artifacts]")
            .expect("start retention draft");
        app.press("role:button[Increase Delete old browser artifacts]")
            .expect("adjust draft");
        app.press_key("ctrl+shift+p")
            .expect("observe before commit");
        app.wait_for("No settings writes")
            .expect("enabling and stepping must not trigger a sweep");
        app.type_text("label:Delete old browser artifacts in days", "")
            .expect("focus age");
        app.press_key("enter").expect("commit first age");
        app.settle();
        app.press_key("ctrl+shift+p").expect("observe age");
        app.wait_for(r#"{"storageCleanup":{"browserArtifactsAfterDays":9}}"#)
            .expect("only the chosen age");
        app.press("role:combobox[Background activity profile]")
            .expect("open profile list");
        app.press("role:option[Performance]")
            .expect("select profile");
        app.settle();
        app.press_key("ctrl+shift+p").expect("observe profile");
        app.wait_for("Performance preset written")
            .expect("profile patch");
    }
}

#[test]
fn project_scope_excludes_storage_actions_and_reports() {
    for window in [DESKTOP, PHONE] {
        let mut app = start(window, true, true);
        app.wait_for("role:button[Reclaim]").unwrap();
        app.press("role:button[Project scope: All projects]")
            .unwrap();
        app.press("role:menuitemradio[Project]").unwrap();
        app.wait_for_gone("role:button[Reclaim]", std::time::Duration::from_secs(5))
            .unwrap();
        assert!(!has_control(&app, "role:button[Delete now]"));
        assert!(!app.screen().shows("Delete old rotated logs"));
        app.press_key("ctrl+shift+u").unwrap();
        app.wait_for("Reclaims 0 cleanups 0").unwrap();
        app.press("role:button[Project scope: Project]").unwrap();
        app.press("role:menuitemradio[All projects]").unwrap();
    }
}
#[test]
fn manual_cleanup_requires_run_capability_rules_and_write_access() {
    for window in [DESKTOP, PHONE] {
        for gate in [Gate::NoRules, Gate::ReadOnly, Gate::RetentionOnly] {
            let mut app = start_gate(window, true, true, false, gate);
            app.wait_for("role:button[Reclaim]").unwrap();
            let query = "role:button[Delete now]";
            if gate == Gate::RetentionOnly {
                assert!(!has_control(&app, query));
            } else {
                assert!(
                    !app.screen()
                        .enabled(query)
                        .expect("disabled cleanup action")
                );
            }
            app.press_key("ctrl+shift+u").unwrap();
            app.wait_for("Reclaims 0 cleanups 0").unwrap();
        }
    }
}

#[test]
fn git_fetch_search_reveals_background_activity_on_maintenance() {
    for window in [DESKTOP, PHONE] {
        let mut app = start(window, true, true);
        app.wait_for("role:combobox[Background activity profile]")
            .expect("Maintenance");
        app.scroll("id:settings-page-content", px(1000.0))
            .expect("scroll below Background activity");
        if window == PHONE {
            app.press("role:button[Search settings]")
                .expect("open compact search");
        }
        app.type_text("role:combobox[Search settings]", "git fetch interval")
            .expect("search");
        app.wait_for("role:option[Git fetch interval]")
            .expect("search result");
        app.clear_commands();
        app.press("role:option[Git fetch interval]")
            .expect("reveal result");
        super::set_search::expect_reveal(&mut app, "id:background-activity");
        open_intervals(&mut app);
        app.wait_for("label:Git fetch interval in seconds")
            .expect("editable interval");
    }
}

fn open_intervals(app: &mut Headless) {
    app.press("role:combobox[Background activity profile]")
        .expect("open profiles");
    app.press("role:option[Advanced]")
        .expect("open interval settings");
    app.wait_for("role:dialog[Background Activity]")
        .expect("interval dialog");
}

#[test]
fn interval_fields_use_the_typescript_bounds_and_ignore_empty_or_invalid_input() {
    let mut app = start(DESKTOP, true, true);
    open_intervals(&mut app);
    assert!(
        !app.screen()
            .enabled("role:button[Decrease Git fetch interval]")
            .expect("Git fetch cannot go below zero")
    );
    for (label, key, expected) in [
        ("Git fetch interval", "automaticGitFetchInterval", 5_000),
        (
            "provider health interval",
            "providerHealthRefreshInterval",
            930_000,
        ),
        (
            "active host power interval",
            "hostPowerMonitorActiveInterval",
            65_000,
        ),
        (
            "idle host power interval",
            "hostPowerMonitorIdleInterval",
            630_000,
        ),
    ] {
        app.press(&format!("role:button[Increase {label}]"))
            .expect("step up");
        app.press_key("ctrl+shift+p").expect("observe the step");
        app.wait_for(&format!("text:/\"{key}\":{expected}/"))
            .expect("the TypeScript step");
    }
    let mut app = start(DESKTOP, true, true);
    open_intervals(&mut app);
    let field = "role:spinbutton[Active host power interval in seconds]";
    for invalid in ["", "abc", "NaN"] {
        app.clear(field).expect("clear the interval");
        if !invalid.is_empty() {
            app.type_text(field, invalid).expect("try an invalid input");
        }
        app.press_key("enter").expect("commit the invalid input");
        assert_eq!(
            app.screen().input_text(field).expect("number field"),
            Some("60")
        );
    }
    app.press_key("ctrl+shift+p").expect("observe writes");
    app.wait_for("No settings writes")
        .expect("invalid input does not write");
    app.clear(field).expect("clear for a valid edit");
    app.type_text(field, "1").expect("type below the minimum");
    app.press_key("enter").expect("commit the numeric input");
    app.press_key("ctrl+shift+p").expect("observe the write");
    app.wait_for(r#"text:/"hostPowerMonitorActiveInterval":5000/"#)
        .expect("minimum is five seconds");
    app.clear(field).expect("clear for another edit");
    app.type_text(field, "99999999999999999")
        .expect("type above the maximum");
    app.press_key("enter").expect("commit the numeric input");
    app.press_key("ctrl+shift+p").expect("observe the write");
    app.wait_for(r#"text:/"hostPowerMonitorActiveInterval":9007199254740991000/"#)
        .expect("NumberField defaults to Number.MAX_SAFE_INTEGER");
}

#[test]
fn the_last_run_is_a_searchable_fold() {
    let mut app = start_gate(DESKTOP, true, true, false, Gate::FoldLink);
    app.press("role:button[Delete now]").expect("run cleanup");
    app.wait_for("id:storage-cleanup-last-run >> role:button[Last run]")
        .expect("anchored disclosure");
    let result = "text:/^Recent log retained/";
    assert!(!app.screen().matches(result).expect("valid result selector"));
    app.press_key("ctrl+shift+k")
        .expect("jump to the fold's anchor");
    app.wait_for(result).expect("the jump opened the fold");
    app.press("role:button[Last run]")
        .expect("close the results");
    app.wait_for_gone(result, std::time::Duration::from_secs(3))
        .expect("the fold can close after a jump");
}

const GIT_INTERVAL: &str = "role:spinbutton[Git fetch interval in seconds]";
const ACTIVE_INTERVAL: &str = "role:spinbutton[Active host power interval in seconds]";
const IDLE_INTERVAL: &str = "role:spinbutton[Idle host power interval in seconds]";

fn draft_interval(app: &mut Headless, field: &str, draft: &str) {
    app.clear(field).expect("clear the interval");
    app.type_text(field, draft).expect("enter a draft");
}

fn expect_interval_write(app: &mut Headless, key: &str, millis: i64) {
    app.press_key("ctrl+shift+p").expect("observe the save");
    app.wait_for(&format!("text:/\"{key}\":{millis}([,}}])/"))
        .expect("the interval patch reached the server");
}

#[test]
fn escape_from_a_focused_interval_closes_the_dialog_and_discards_the_draft() {
    let mut app = start(DESKTOP, true, true);
    open_intervals(&mut app);
    draft_interval(&mut app, GIT_INTERVAL, "45");
    app.press_key("escape").expect("dismiss the editor");
    app.wait_for_gone(
        "role:dialog[Background Activity]",
        std::time::Duration::from_secs(3),
    )
    .expect("one Escape closes the dialog");
    app.press_key("ctrl+shift+p").expect("observe writes");
    app.wait_for("No settings writes")
        .expect("Escape discards the draft");
    open_intervals(&mut app);
    assert_eq!(
        app.screen().input_text(GIT_INTERVAL).expect("number field"),
        Some("0")
    );
}

#[test]
fn escape_from_another_interval_preserves_the_edit_committed_on_blur() {
    let mut app = start_interval_replies();
    draft_interval(&mut app, ACTIVE_INTERVAL, "65");
    draft_interval(&mut app, IDLE_INTERVAL, "90");
    expect_interval_write(&mut app, "hostPowerMonitorActiveInterval", 65_000);
    app.press_key("escape")
        .expect("dismiss from the idle interval");
    app.wait_for_gone(
        "role:dialog[Background Activity]",
        std::time::Duration::from_secs(3),
    )
    .expect("one Escape closes the dialog");
    app.press_key("ctrl+shift+w")
        .expect("count settings writes");
    app.wait_for("Observed 1 settings writes")
        .expect("only the active interval was committed");
    app.press_key("ctrl+shift+e").expect("acknowledge the save");
    app.wait_for("Answered 1 settings writes")
        .expect("answered");
    app.press("role:button[Configure advanced background activity]")
        .expect("reopen the editor");
    app.wait_for("role:dialog[Background Activity]")
        .expect("reopened editor");
    assert_eq!(
        app.screen()
            .input_text(ACTIVE_INTERVAL)
            .expect("active field"),
        Some("65")
    );
    assert_eq!(
        app.screen().input_text(IDLE_INTERVAL).expect("idle field"),
        Some("600")
    );
}

#[test]
fn interval_keys_commit_native_linux_edits() {
    let mut app = start(DESKTOP, true, true);
    open_intervals(&mut app);
    draft_interval(&mut app, GIT_INTERVAL, "45");
    app.press_key("up").expect("step an edited input");
    expect_interval_write(&mut app, "automaticGitFetchInterval", 50_000);
    draft_interval(&mut app, GIT_INTERVAL, "45");
    app.press_key("shift+up").expect("large step");
    expect_interval_write(&mut app, "automaticGitFetchInterval", 55_000);
    draft_interval(&mut app, GIT_INTERVAL, "45");
    app.press_key("down").expect("step down");
    expect_interval_write(&mut app, "automaticGitFetchInterval", 40_000);
    draft_interval(&mut app, GIT_INTERVAL, "45");
    app.press_key("shift+down").expect("large step down");
    expect_interval_write(&mut app, "automaticGitFetchInterval", 35_000);
    draft_interval(&mut app, ACTIVE_INTERVAL, "1");
    app.press_key("up").expect("step from the typed value");
    expect_interval_write(&mut app, "hostPowerMonitorActiveInterval", 6_000);
    draft_interval(&mut app, ACTIVE_INTERVAL, "60");
    app.press_key("home").expect("jump to the minimum");
    expect_interval_write(&mut app, "hostPowerMonitorActiveInterval", 5_000);
}

#[test]
fn an_interval_commits_on_blur_and_rounds_half_up() {
    let mut app = start(DESKTOP, true, true);
    open_intervals(&mut app);
    draft_interval(&mut app, GIT_INTERVAL, "45.5");
    app.press_key("tab").expect("leave the interval");
    expect_interval_write(&mut app, "automaticGitFetchInterval", 46_000);
    draft_interval(&mut app, ACTIVE_INTERVAL, "67");
    app.type_text(IDLE_INTERVAL, "")
        .expect("move pointer focus to the other field");
    expect_interval_write(&mut app, "hostPowerMonitorActiveInterval", 67_000);
}

#[test]
fn click_stepping_clamps_the_draft_first_and_idle_has_a_five_second_minimum() {
    let mut app = start(DESKTOP, true, true);
    open_intervals(&mut app);
    draft_interval(&mut app, ACTIVE_INTERVAL, "1");
    app.press("role:button[Increase active host power interval]")
        .expect("step from the bound");
    expect_interval_write(&mut app, "hostPowerMonitorActiveInterval", 10_000);
    draft_interval(&mut app, IDLE_INTERVAL, "1");
    app.press_key("enter").expect("commit idle below its bound");
    expect_interval_write(&mut app, "hostPowerMonitorIdleInterval", 5_000);
}

#[test]
fn the_last_run_stays_open_when_the_report_changes() {
    let mut app = start_gate(DESKTOP, true, true, false, Gate::FoldLink);
    app.press("role:button[Delete now]").expect("run cleanup");
    app.wait_for("id:storage-cleanup-last-run >> text:0 removed, 1 kept")
        .expect("summary survives while folded");
    app.press("role:button[Last run]")
        .expect("open the results");
    app.wait_for("text:/^Recent log retained/")
        .expect("first report");
    app.press("role:button[Delete now]")
        .expect("run cleanup again");
    app.wait_for("text:/^New report kept the log/")
        .expect("new report is visible without reopening");
    app.wait_for("id:storage-cleanup-last-run >> text:0 removed, 2 kept")
        .expect("summary updates in the open disclosure");
}

fn start_interval_replies() -> Headless {
    let mut app = start_gate(DESKTOP, true, true, false, Gate::IntervalReplies);
    open_intervals(&mut app);
    app
}

#[test]
fn a_saved_interval_follows_the_server_and_an_unchanged_commit_does_not_write_again() {
    let mut app = start_interval_replies();
    draft_interval(&mut app, ACTIVE_INTERVAL, "65");
    app.press_key("tab").expect("save on blur");
    expect_interval_write(&mut app, "hostPowerMonitorActiveInterval", 65_000);
    app.press_key("ctrl+shift+e")
        .expect("acknowledge and broadcast the interval");
    app.wait_for("Answered 1 settings writes")
        .expect("first write answered");
    app.press("role:button[Done]").expect("close the editor");
    app.press("role:button[Configure advanced background activity]")
        .expect("reopen saved profile");
    app.wait_for("role:dialog[Background Activity]")
        .expect("reopened editor");
    assert_eq!(
        app.screen()
            .input_text(ACTIVE_INTERVAL)
            .expect("saved field"),
        Some("65")
    );
    draft_interval(&mut app, ACTIVE_INTERVAL, "65");
    app.press_key("enter").expect("commit the unchanged value");
    app.press_key("ctrl+shift+w")
        .expect("count settings writes");
    app.wait_for("Observed 1 settings writes")
        .expect("no duplicate write");
}

#[test]
fn a_stale_refusal_leaves_a_newer_commit_of_the_same_number_visible() {
    let mut app = start_interval_replies();
    for value in ["65", "70", "65"] {
        draft_interval(&mut app, ACTIVE_INTERVAL, value);
        app.press_key("enter").expect("commit the draft");
    }
    expect_interval_write(&mut app, "hostPowerMonitorActiveInterval", 65_000);
    app.press_key("ctrl+shift+f")
        .expect("reject the first write");
    app.wait_for("Setting not saved")
        .expect("first refusal was handled");
    assert_eq!(
        app.screen()
            .input_text(ACTIVE_INTERVAL)
            .expect("optimistic field"),
        Some("65")
    );
}

#[test]
fn a_refused_commit_preserves_a_new_uncommitted_draft() {
    let mut app = start_interval_replies();
    draft_interval(&mut app, ACTIVE_INTERVAL, "65");
    app.press_key("enter").expect("commit the draft");
    expect_interval_write(&mut app, "hostPowerMonitorActiveInterval", 65_000);
    draft_interval(&mut app, ACTIVE_INTERVAL, "77");
    app.press_key("ctrl+shift+f")
        .expect("reject the pending write");
    app.wait_for("Setting not saved")
        .expect("refusal was handled");
    assert_eq!(
        app.screen()
            .input_text(ACTIVE_INTERVAL)
            .expect("unsaved draft"),
        Some("77")
    );
    app.press_key("tab")
        .expect("commit the newer draft on blur");
    expect_interval_write(&mut app, "hostPowerMonitorActiveInterval", 77_000);
}

#[test]
fn small_steps_round_back_and_end_has_no_configured_maximum() {
    let mut app = start(DESKTOP, true, true);
    open_intervals(&mut app);
    draft_interval(&mut app, ACTIVE_INTERVAL, "60");
    for key in ["alt+up", "alt+down", "end"] {
        app.press_key(key).expect("press a non-writing key");
        assert_eq!(
            app.screen().input_text(ACTIVE_INTERVAL).expect("field"),
            Some("60")
        );
    }
    app.press_key("ctrl+shift+p").expect("observe writes");
    app.wait_for("No settings writes")
        .expect("all three keys preserve the interval");
}

/// The write the fixture last observed, as the `ctrl+shift+p` observer shows it.
fn observed_write(app: &mut Headless) -> String {
    app.press_key("ctrl+shift+p").expect("observe writes");
    app.screen()
        .texts()
        .into_iter()
        .find(|t| {
            t.starts_with('{') || t.starts_with("No settings") || t.starts_with("Performance")
        })
        .map(|t| t.to_string())
        .unwrap_or_default()
}

/// The interval keys are bound only while the field has focus. Once focus moves to another
/// control, Up, Down, Shift+Up and Home step nothing.
#[test]
fn interval_keys_stop_once_focus_leaves_the_field() {
    let mut app = start(DESKTOP, true, true);
    open_intervals(&mut app);
    app.clear(ACTIVE_INTERVAL).expect("focus the interval");
    app.type_text(ACTIVE_INTERVAL, "60").expect("type a value");
    app.press("role:switch[Pause on battery]")
        .expect("move focus to a switch");
    let after_switch = observed_write(&mut app);
    for key in ["up", "down", "shift+up", "home"] {
        app.press_key(key).expect("press a key outside the field");
    }
    assert_eq!(
        observed_write(&mut app),
        after_switch,
        "a key outside the field wrote"
    );
    assert_eq!(
        app.screen()
            .input_text(ACTIVE_INTERVAL)
            .expect("number field"),
        Some("60")
    );
}

/// TS `IntervalSecondsField`: when the field's saved value changes, the draft follows it.
#[test]
fn a_broadcast_of_the_saved_value_replaces_the_draft() {
    let mut app = start_interval_replies();
    draft_interval(&mut app, ACTIVE_INTERVAL, "65");
    app.press_key("enter").expect("commit 65");
    expect_interval_write(&mut app, "hostPowerMonitorActiveInterval", 65_000);
    draft_interval(&mut app, ACTIVE_INTERVAL, "70");
    app.press_key("ctrl+shift+e")
        .expect("acknowledge and broadcast 65");
    app.wait_for("Answered 1 settings writes")
        .expect("answered");
    assert_eq!(
        app.screen()
            .input_text(ACTIVE_INTERVAL)
            .expect("number field"),
        Some("65")
    );
}
