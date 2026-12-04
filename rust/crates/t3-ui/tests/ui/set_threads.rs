//! SET-THREADS: headless tests of Settings: threads with no connected environment.

use t3_ui::state::nav::SettingsPage;

use crate::set_shell::{Remote, ReviewFixture, start, start_connected, start_connected_with};

/// Tall enough for the whole page: `matches` sees only views inside the viewport.
const TALL: (f32, f32) = (1280.0, 4000.0);

#[test]
fn without_an_environment_server_rows_are_inert_and_auto_settle_is_hidden() {
    let mut app = start(TALL, SettingsPage::Threads);
    app.wait_for("Usage limits").expect("threads page");
    app.wait_for("Applying settings for")
        .expect("the scope sentence");
    app.wait_for("Connect an environment to choose its text generation model.")
        .expect("text generation needs a target");
    // `hasServerTargets`: no connected environment, no Auto-settle section.
    assert!(!app.screen().shows("Auto-settle"));
    // A server row's control is inert, one element named by the web's reason.
    assert!(
        app.screen()
            .matches(
                "id:auto-resume-limited-threads >> label:This connection lacks permission to change settings on the selected environment."
            )
            .expect("selector")
    );
    // New threads defaults, with no environment to read providers from.
    for row in [
        "New threads",
        "Model",
        "Fallback model",
        "Permissions",
        "Workspace",
    ] {
        assert!(app.screen().shows(row), "{row}");
    }
    // The snooze menu's options: the default presets, one remove button each.
    assert!(app.screen().shows("Snooze options"));
    assert!(
        app.screen()
            .matches("role:button[Add option]")
            .expect("selector")
    );
    assert!(
        app.screen()
            .matches("role:button[Remove snooze option 1]")
            .expect("selector")
    );
    app.press("role:button[Advanced]").expect("open the fold");
    app.wait_for("Thread title instructions")
        .expect("title instructions row");
    assert!(app.screen().shows("Response streaming"));
}

#[test]
fn a_connected_environment_shows_where_values_come_from_and_its_administrator_locks() {
    let mut app = start_connected(
        TALL,
        SettingsPage::Threads,
        Remote {
            auto_resume: true,
            policy: true,
        },
    );
    // `autoResumeLimitedThreads` differs from the built-in default on the environment.
    app.wait_for("id:auto-resume-limited-threads >> label:/^Set on the environment/")
        .expect("the inheritance marker names the environment");
    // The policy locks `snoozeLimitedThreads`: the lock wins over the switch.
    app.wait_for("Managed by Acme.")
        .expect("the administrator's lock");
    assert!(
        app.screen()
            .matches("id:snooze-limited-threads >> label:Managed by Acme.")
            .expect("selector")
    );
    // A press on the locked switch reaches nothing; the unlocked row still writes.
    let _ = app.press("role:switch[Snooze until limits reset]");
    app.press("role:switch[Resume after usage limits]")
        .expect("turn auto-resume off");
    app.press("id:read-server").expect("read the server");
    app.wait_for("Updates 1")
        .expect("one settings write, none from the locked row");
    app.wait_for("text:/\"autoResumeLimitedThreads\":false/")
        .expect("the patch the environment received");
}

#[test]
fn without_a_policy_values_at_the_built_in_default_say_so() {
    let mut app = start_connected(TALL, SettingsPage::Threads, Remote::default());
    app.wait_for("id:auto-resume-limited-threads >> label:/^Built-in default/")
        .expect("the marker says the value is the default");
    assert!(
        app.screen()
            .matches("role:switch[Snooze until limits reset]")
            .expect("selector")
    );
    assert!(!app.screen().shows("Managed by Acme."));
}

/// Rule 7: a select disposes its content when it closes, and the write must still be sent.
#[test]
fn picking_an_option_in_a_select_sends_one_settings_write_after_it_closes() {
    let mut app = start_connected(TALL, SettingsPage::Threads, Remote::default());
    app.press("role:combobox[Default workspace]")
        .expect("open the select");
    app.wait_for("role:option[New worktree]")
        .expect("its options");
    app.press("role:option[New worktree]").expect("pick");
    app.wait_for_gone("role:option", std::time::Duration::from_secs(5))
        .expect("the select closed");
    app.press("id:read-server").expect("read the server");
    app.wait_for("Updates 1")
        .expect("one settings write after the select closed");
    app.wait_for("text:/\"defaultThreadEnvMode\":\"worktree\"/")
        .expect("the patch the environment received");
}

#[test]
fn a_scoped_toggle_names_the_environment_that_lost_its_reply() {
    let mut app = start_connected_with(
        TALL,
        SettingsPage::Threads,
        Remote::default(),
        ReviewFixture::ScopedSettingsLostReply,
    );
    app.press("role:switch[Resume after usage limits]")
        .expect("toggle on both environments");
    app.press("id:read-server").expect("read the pending write");
    app.wait_for("Updates 1")
        .expect("Office received the write");
    app.press_key("ctrl+shift+e").expect("disconnect Office");
    app.wait_for("Connection lost. The change may not have applied.")
        .expect("uncertain result");
    app.wait_for(r"text:/^The change may not have applied on Office\.\s+Saved on Laptop\.$/")
        .expect("the toast identifies both outcomes");
}

/// The text generation picker lists only models that write text, as the web filters
/// `supportsTextGeneration` before `useTextGenerationTargets` (SettingsPanels.tsx).
#[test]
fn the_text_generation_picker_offers_only_text_generation_models() {
    let mut app = start_connected_with(
        TALL,
        SettingsPage::Threads,
        Remote::default(),
        ReviewFixture::ImageModel,
    );
    app.wait_for("id:text-generation-model >> role:button[GPT Fixture]")
        .expect("the text generation picker");
    app.press("id:text-generation-model >> role:button[GPT Fixture]")
        .expect("open the picker");
    app.wait_for("role:button[/, Codex$/]")
        .expect("the picker lists Codex models");
    assert!(
        !app.screen()
            .matches("role:button[/Image Fixture/]")
            .expect("selector"),
        "a model that can't write text is offered"
    );
}

#[test]
fn resetting_a_project_override_restores_the_environment_workspace() {
    let mut app = start_connected_with(
        TALL,
        SettingsPage::Threads,
        Remote::default(),
        ReviewFixture::ProjectInheritance,
    );
    app.press("role:button[Project scope: All projects]")
        .expect("scope menu");
    app.press("role:menuitemradio[Project]")
        .expect("select Project");
    app.wait_for("id:new-threads >> label:/^Overridden for this project/")
        .expect("project inheritance marker");
    app.wait_for("id:new-threads >> text:Current checkout")
        .expect("project's workspace");
    app.press("id:new-threads >> role:button[Reset Workspace to default]")
        .expect("reset the override");
    app.press_key("ctrl+shift+i")
        .expect("server confirms the clear");
    app.wait_for("id:new-threads >> text:New worktree")
        .expect("environment's workspace restored");
    app.wait_for("id:new-threads >> label:/^Inherited from /")
        .expect("environment inheritance marker");
}
