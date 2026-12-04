//! The agents section on the real welcome route.

#[test]
fn available_agents_expand_on_the_welcome_page() {
    let mut app = super::onb_1::open(t3_ui::state::nav::Route::Welcome);
    app.wait_for("Agents").expect("agents section");
    app.wait_for("More agents in the ACP Registry")
        .expect("empty list opens setup");
    app.press("role:button[Set up an agent]").expect("collapse");
    assert!(!app.screen().shows("More agents in the ACP Registry"));
}

#[test]
fn a_ready_agent_enables_start_and_hides_the_skip_action() {
    let mut app = super::onb_1::open_with(t3_ui::state::nav::Route::Welcome, false, true);
    app.wait_for("Ready").expect("ready agent");
    assert!(app.screen().enabled("role:button[Start]").expect("start"));
    assert!(!app.screen().shows("Start without an agent"));
    app.press("role:button[Start]").expect("finish");
    app.wait_for("Select a thread").expect("home");
}

#[test]
fn setup_terminal_pretypes_once_and_closes_without_submitting() {
    use futures::{StreamExt, executor::LocalPool, task::LocalSpawnExt};
    use std::rc::Rc;
    use t3_client::{
        ClientStore,
        composition::{ClientRuntime, Spawner, first_run::SetupTerminalState},
        testing::environment::FakeEnvironment,
        types::{ThreadId, ThreadKey},
    };
    use t3_contracts::{
        orchestration_v2::OrchestrationV2CreationSource, provider_instance::ProviderInstanceId,
    };
    let mut pool = LocalPool::new();
    let spawner = pool.spawner();
    let spawn: Spawner = Rc::new(move |task| spawner.spawn_local(task).expect("schedule"));
    let server = FakeEnvironment::new("env", spawn.clone());
    server.set_permissions(&[
        "orchestration:read",
        "orchestration:operate",
        "terminal:operate",
    ]);
    let client = ClientRuntime::new(
        server.platform(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        spawn,
    );
    let env = pool.run_until(client.pair(server.pairing())).expect("pair");
    pool.run_until_stalled();
    let key = ThreadKey {
        environment: env,
        thread: ThreadId("onboarding-agent-setup".into()),
    };
    for (command, expected) in [
        ("codex login", SetupTerminalState::Ready),
        ("line\nbreak", SetupTerminalState::WriteFailed),
    ] {
        let mut events = client.first_run().setup_terminal(
            key.clone(),
            "setup".into(),
            "/workspace".into(),
            ProviderInstanceId("codex".into()),
            command.into(),
        );
        assert_eq!(pool.run_until(events.next()), Some(expected));
        drop(events);
        pool.run_until_stalled();
    }
    let writes = server.calls("terminal.write");
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0]["data"], "codex login");
    assert_eq!(server.calls("terminal.close").len(), 2);
}

mod codex_sign_in {
    use super::super::onb_1::{AUTH_START, Controls, REFRESH, UPDATE_SETTINGS, launch_codex};
    use nsh_testing::Headless;
    use std::time::{Duration, Instant};

    const SET_UP: &str = "role:button[Set up: Fixture Codex]";
    const LOST: &str = "Connection lost. The change may not have applied.";
    const STALE: &str = "Connection or selection changed. Review and try again.";
    const WRAPPED: &str = "Could not start sign-in";

    fn settle_until(app: &mut Headless, what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: {:?}",
                app.screen().texts()
            );
            app.settle();
        }
    }

    fn calls(host: &Controls, method: &'static str) -> usize {
        host.inspect(move |p| {
            let _ = p.held.borrow().len();
            p.server.calls(method).len()
        })
    }

    fn press_sign_in(app: &mut Headless, button: &str) {
        app.wait_for(SET_UP).expect("Codex listed");
        app.press(SET_UP).expect("open Codex setup");
        let button = format!("role:button[{button}]");
        app.wait_for(&button).expect("sign-in button");
        app.press(&button).expect("start sign-in");
    }

    /// After the notice: the reconnected page sent nothing more and opened no page.
    fn assert_settled_without_a_start(app: &mut Headless, host: &Controls, starts: usize) {
        // The reconnect waits out its backoff on the fake clock.
        settle_until(app, "the reconnect", || {
            host.inspect(|p| p.server.host_platform().advance(1_000));
            host.inspect(|p| {
                p.client
                    .first_run()
                    .local_sign_in(&t3_client::types::EnvironmentId("env".into()))
            })
        });
        app.wait_for("Code with your ChatGPT subscription.")
            .expect("reconnected");
        app.settle();
        assert_eq!(calls(host, AUTH_START), starts, "never sent again");
        assert!(
            host.inspect(|p| p.server.host_platform().opened_urls().is_empty()),
            "no sign-in page opened"
        );
        assert!(!app.screen().shows(WRAPPED), "no sign-in error toast");
    }

    #[test]
    fn a_lost_sign_in_start_reply_is_reported_as_uncertain() {
        let (mut app, host) = launch_codex(true, false);
        press_sign_in(&mut app, "Open sign-in page");
        settle_until(&mut app, "the sign-in start", || {
            calls(&host, AUTH_START) == 1
        });
        host.inspect(|p| p.server.disconnect_sockets());
        app.wait_for(LOST).expect("uncertain delivery notice");
        assert!(!app.screen().shows(WRAPPED));
        assert_settled_without_a_start(&mut app, &host, 1);
    }

    #[test]
    fn a_sign_in_asked_before_a_reconnect_is_refused_as_a_session_change() {
        let (mut app, host) = launch_codex(true, true);
        press_sign_in(&mut app, "Open sign-in page");
        // The sign-in waits for the managed runtime's install state, which never comes.
        app.settle();
        assert_eq!(calls(&host, AUTH_START), 0);
        host.inspect(|p| p.server.disconnect_sockets());
        app.wait_for(STALE).expect("session refusal");
        assert!(!app.screen().shows(WRAPPED));
        assert_settled_without_a_start(&mut app, &host, 0);
    }

    #[test]
    fn a_reconnect_while_turning_on_managed_setup_refuses_the_sign_in() {
        let (mut app, host) = launch_codex(false, false);
        app.wait_for(SET_UP).expect("Codex listed");
        app.press(SET_UP).expect("open Codex setup");
        app.wait_for("role:button[Continue with ChatGPT]")
            .expect("sign-in button");
        // The welcome page refreshes its providers once as it opens.
        let before = calls(&host, REFRESH);
        app.press("role:button[Continue with ChatGPT]")
            .expect("start sign-in");
        // Managed setup was saved, and its provider refresh is still on its way.
        settle_until(&mut app, "the provider refresh", || {
            calls(&host, UPDATE_SETTINGS) == 1 && calls(&host, REFRESH) > before
        });
        host.inspect(|p| p.server.disconnect_sockets());
        app.wait_for(STALE).expect("session refusal");
        assert!(!app.screen().shows("remote ChatGPT sign-in handoff"));
        assert!(!app.screen().shows(WRAPPED));
        assert_settled_without_a_start(&mut app, &host, 0);
    }

    #[test]
    fn a_lost_setup_change_reply_is_reported_as_uncertain() {
        let (mut app, host) = launch_codex(true, false);
        press_sign_in(&mut app, "Use existing CLI");
        settle_until(&mut app, "the setup change", || {
            calls(&host, UPDATE_SETTINGS) == 1
        });
        host.inspect(|p| p.server.disconnect_sockets());
        app.wait_for(LOST).expect("uncertain delivery notice");
        assert!(!app.screen().shows("Could not save Codex setup"));
        assert_eq!(calls(&host, UPDATE_SETTINGS), 1, "never sent again");
    }
}
