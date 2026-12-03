//! Thread banner regressions from the lane 29 review.
use super::*;

#[test]
fn dismissing_a_local_error_reveals_the_server_error() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(Scene::LocalOverServer, 800.);
    app.wait_for("Stop refused").expect("local error first");
    assert!(!app.screen().shows("Provider crashed"));
    app.press("role:button[Dismiss error]").expect("dismiss");
    app.wait_for_gone("Stop refused", nsh_testing::WAIT)
        .expect("local error dismissed");
    app.wait_for("Provider crashed")
        .expect("server error revealed");
}

#[test]
fn resuming_a_goal_with_an_unavailable_provider_is_silent() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(Scene::GoalUnavailable, 800.);
    app.wait_for("Goal paused Keep the timeline useful")
        .expect("paused goal");
    app.press("role:button[Resume]").expect("resume");
    assert_eq!(calls(&mut app, "dispatch"), json!([]));
    assert_eq!(app.screen().count("role:button[Dismiss error]"), Ok(0));
    assert_eq!(app.screen().count("id:toast-title"), Ok(0));
}

#[test]
fn goal_refused_after_selection_changes_shows_a_toast() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(Scene::GoalSelectionChanged, 800.);
    app.wait_for("Goal paused Keep the timeline useful")
        .expect("paused goal");
    app.press_key("f7").expect("gate outbox staging");
    app.press("role:button[Resume]").expect("resume");
    app.press_key("f8").expect("select another thread");
    app.wait_for("Connection or selection changed. Review and try again.")
        .expect("shared refusal toast");
    assert_eq!(app.screen().count("id:toast-title"), Ok(1));
    assert_eq!(app.screen().count("role:button[Dismiss error]"), Ok(0));
    assert_eq!(calls(&mut app, "dispatch"), json!([]));
}

/// TS: dismissing a thread error is local UI state; it never needs a live session.
#[test]
fn error_dismiss_works_while_disconnected() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(Scene::DismissOffline, 800.);
    app.wait_for("Provider crashed").expect("thread error");
    app.press("id:drop-connection").expect("drop");
    app.wait_for("Offline").expect("connection dropped");
    app.press("role:button[Dismiss error]").expect("dismiss");
    app.wait_for_gone("Provider crashed", std::time::Duration::from_secs(2))
        .expect("dismiss error while offline");
}

/// TS: copying the admin request is a local clipboard write; it never needs a live session.
#[test]
fn copy_admin_request_works_while_disconnected() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(Scene::Copy, 1000.);
    app.wait_for("ChatGPT usage limit reached")
        .expect("usage banner");
    app.press("id:drop-connection").expect("drop");
    app.wait_for("Offline").expect("connection dropped");
    app.press("role:button[Copy request for admin]")
        .expect("copy");
    app.wait_for("Request copied").expect("copy while offline");
}

/// TS sendStandaloneCommand clears the thread error before a goal command
/// (`setThreadError(threadId, null)`); a successful Clear leaves no stale Stop failure.
#[test]
fn goal_command_clears_a_stale_local_error() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(Scene::StopFailureThenGoal, 800.);
    app.wait_for("Running · cargo check")
        .expect("background command");
    app.press("role:button[Stop]").expect("stop");
    app.wait_for("Stop refused").expect("thread banner");
    app.press("role:button[Clear]").expect("goal clear");
    app.wait_for_gone("Stop refused", std::time::Duration::from_secs(2))
        .expect("stale local Stop failure cleared");
    let dispatch = calls(&mut app, "dispatch");
    assert!(
        dispatch
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["text"] == "/goal clear"),
        "goal clear not sent"
    );
    assert!(
        !app.screen().shows("Stop refused"),
        "stale local Stop failure still shown after a successful goal command"
    );
}

fn begin_checkout_restore(app: &mut Headless) {
    app.wait_for("Branch changed from").expect("branch notice");
    app.press("role:button[Restore branch]").expect("restore");
    app.wait_for("Switch to feature/now?").expect("confirm");
    app.press("role:button[Switch branch]")
        .expect("confirm restore");
}

#[test]
fn restore_metadata_failure_title() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(Scene::BranchMetadataFailure, 800.);
    begin_checkout_restore(&mut app);
    app.wait_for("Metadata refused").expect("failure toast");
    assert!(
        app.screen()
            .shows("Checkout switched, but the thread could not be updated")
    );
}

#[test]
fn restore_reports_the_confirmed_checkout_when_the_metadata_reply_is_lost() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(Scene::BranchMetadataReplyLost, 800.);
    begin_checkout_restore(&mut app);
    let dispatch = calls(&mut app, "dispatch");
    assert_eq!(dispatch[0]["type"], "thread.metadata.update");
    assert_eq!(dispatch[0]["branch"], "feature/now-renamed");
    app.press("id:drop-connection")
        .expect("drop metadata reply");
    app.wait_for("Connection lost. The change may not have applied.")
        .expect("unknown metadata delivery");
    assert!(
        app.screen()
            .shows("Checkout switched, but the thread could not be updated")
    );
}

/// TS sanitizes only local errors; a server runtime error that ends in "disconnected." shows.
#[test]
fn server_error_ending_in_disconnected_is_shown() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(Scene::ProviderDisconnected, 800.);
    let shown = app.wait_for_within(
        "Codex app server disconnected.",
        std::time::Duration::from_secs(3),
    );
    assert!(shown.is_ok(), "server runtime error hidden");
}

#[test]
fn branch_notice_can_be_dismissed_while_disconnected() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(Scene::Branch, 800.);
    app.wait_for("Branch changed from").expect("branch notice");
    app.press("id:drop-connection").expect("drop");
    app.wait_for("Offline").expect("connection dropped");
    app.press("role:button[Dismiss branch change notice]")
        .expect("dismiss");
    app.wait_for_gone("Branch changed from", std::time::Duration::from_secs(2))
        .expect("dismiss branch notice while offline");
}

#[test]
fn sync_line_stays_hidden_after_disconnect() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(Scene::DismissOffline, 800.);
    app.wait_for("Provider crashed")
        .expect("thread shell shown");
    app.press("id:drop-connection").expect("drop");
    app.wait_for("Offline").expect("connection dropped");
    assert!(
        app.wait_for_within("Syncing messages...", std::time::Duration::from_secs(1))
            .is_err()
    );
}

#[test]
fn filtered_local_transport_error_falls_back_to_server_error() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(Scene::LocalTransportError, 800.);
    app.wait_for_within("A provider failure", std::time::Duration::from_secs(2))
        .expect("server error shown");
}

#[test]
fn full_error_toggle_uses_utf16_length() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(Scene::UnicodeError, 800.);
    app.wait_for("role:button[Dismiss error]")
        .expect("banner drawn");
    assert_eq!(app.screen().count("role:button[Show full error]"), Ok(0));
}

#[test]
fn open_question_opens_the_side_chat_in_the_parent_panel() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(Scene::PanelQuestion, 800.);
    app.wait_for("Side chat needs input")
        .expect("side chat waiting");
    app.press("role:button[Open question]")
        .expect("open question");
    app.wait_for("text:side-chat:child")
        .expect("parent panel opened");
    assert!(app.screen().shows("parent"));
}

#[test]
fn embedded_side_chat_mutation_requires_the_panel_tab_to_be_active() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(Scene::PanelForce, 800.);
    app.wait_for("role:button[Force stop]")
        .expect("side chat force stop");
    app.press("role:button[Force stop]")
        .expect("stale panel action");
    app.wait_for("Connection or selection changed. Review and try again.")
        .expect("action refused");
    assert_eq!(calls(&mut app, "force"), json!([]));

    app.press("id:select-side-chat").expect("select side chat");
    app.wait_for("text:side-chat:child").expect("selected tab");
    app.press("role:button[Force stop]")
        .expect("selected side chat action");
    app.wait_for_gone(
        "role:button[Force stopping...]",
        std::time::Duration::from_secs(5),
    )
    .expect("Force stop finished");
    assert_eq!(
        calls(&mut app, "force"),
        json!([{"threadId":"child","runId":"run"}])
    );
}

#[test]
fn composer_send_clears_a_stale_local_error() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(Scene::StopFailureThenGoal, 800.);
    app.wait_for("Running · cargo check")
        .expect("background command");
    app.press("role:button[Stop]").expect("stop");
    app.wait_for("Stop refused").expect("thread banner");
    app.press("id:send-message").expect("send composer message");
    app.wait_for_gone("Stop refused", std::time::Duration::from_secs(2))
        .expect("stale local Stop failure cleared");
    assert!(
        calls(&mut app, "dispatch")
            .as_array()
            .unwrap()
            .iter()
            .any(|call| call["text"] == "Continue work")
    );
}
