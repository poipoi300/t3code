//! Archived thread settings interactions over the live client.

use crate::set_scheduled_tasks::{
    archive_background_fixture, archive_without_delete_confirmation, error_fixture,
    lagging_archive_shell_fixture, live_change_archive_fixture, mixed_archive_fixture, read_calls,
    reconnect_archive_fixture, start,
};

#[test]
fn groups_archives_and_restores_or_deletes_with_confirmation() {
    let mut app = archive_background_fixture();
    app.wait_for("role:header[Project]").expect("project group");
    app.wait_for("Newer archive")
        .expect("archived shell loaded");
    app.wait_for("Older archive").expect("both archived rows");
    app.press("role:button[Unarchive Newer archive]")
        .expect("restore");
    app.wait_for_gone("Newer archive", nsh_testing::WAIT)
        .expect("restored from archived list");
    app.press("role:button[Delete Older archive]")
        .expect("ask to delete");
    app.wait_for("Delete thread \"Older archive\"?")
        .expect("delete asks before sending");
    app.press("role:button[Cancel]")
        .expect("keep archived thread");
    let [_, _, _, _, dispatches] = read_calls(&mut app);
    assert_eq!(dispatches.len(), 1, "cancelling leaves the thread archived");
    app.press("role:button[Delete Older archive]")
        .expect("ask again");
    app.press("role:button[Confirm]").expect("delete");
    app.wait_for("No archived threads")
        .expect("refreshed empty state");
    let [_, _, _, _, dispatches] = read_calls(&mut app);
    let [restore, delete] = dispatches.as_slice() else {
        panic!("expected two thread actions: {dispatches:?}")
    };
    assert_eq!(restore["type"], "thread.unarchive");
    assert_eq!(restore["threadId"], "newer");
    assert_eq!(delete["type"], "thread.delete");
    assert_eq!(delete["threadId"], "older");
}

#[test]
fn settings_archive_delete_respects_disabled_confirmation() {
    delete_without_confirmation(false);
}

#[test]
fn standalone_archive_delete_respects_disabled_confirmation() {
    delete_without_confirmation(true);
}

fn delete_without_confirmation(standalone: bool) {
    let mut app = archive_without_delete_confirmation(standalone);
    app.wait_for("role:group[Older archive]")
        .expect("archived thread");
    if standalone {
        app.right_click("role:group[Older archive]")
            .expect("open archive row menu");
        app.press("role:menuitem[Delete]")
            .expect("delete from menu");
    } else {
        app.press("role:button[Delete Older archive]")
            .expect("delete from settings");
    }
    assert!(
        !app.screen()
            .matches("role:button[Confirm]")
            .expect("confirm selector"),
        "delete confirmation is disabled"
    );
    let [_, _, _, _, actions] = read_calls(&mut app);
    let [delete] = actions.as_slice() else {
        panic!("expected one delete command: {actions:?}");
    };
    assert_eq!(delete["type"], "thread.delete");
    assert_eq!(delete["threadId"], "older");
}

#[test]
fn newer_archived_snapshot_can_restore_a_thread_from_a_lagging_live_shell() {
    let mut app = lagging_archive_shell_fixture();
    app.wait_for("Newer archive")
        .expect("newer archive snapshot still shows the thread");
    app.press("role:button[Unarchive Newer archive]")
        .expect("restore the archived thread");
    let [_, _, _, _, dispatches] = read_calls(&mut app);
    let [restore] = dispatches.as_slice() else {
        panic!("expected a restore despite the lagging live shell: {dispatches:?}");
    };
    assert_eq!(restore["type"], "thread.unarchive");
    assert_eq!(restore["threadId"], "newer");
}

#[test]
fn project_scope_filters_archives() {
    let mut app = start(true, true);
    app.wait_for("Newer archive")
        .expect("first project archive");
    app.wait_for("Older archive")
        .expect("second project archive");
    app.wait_for("role:header[Other project]")
        .expect("separate project group");
    app.press("role:button[Project scope: All projects]")
        .expect("open project scope");
    app.press("role:menuitemradio[Other project]")
        .expect("select second project");
    app.wait_for_gone("Newer archive", nsh_testing::WAIT)
        .expect("first project is out of scope");
    app.wait_for("Older archive")
        .expect("selected project still visible");
}

#[test]
fn archive_loading_and_error_are_distinct_from_empty() {
    let mut app = error_fixture(true);
    app.wait_for("Loading archived threads")
        .expect("archive request held");
    app.press_key("ctrl+shift+y")
        .expect("answer archive request with an error");
    app.wait_for("Could not load archived threads")
        .expect("failure shown");
    assert!(app.screen().shows("Failed to load archived threads."));
    assert!(!app.screen().shows("credential=secret"));
    assert!(!app.screen().shows("No archived threads"));
}

#[test]
fn hides_live_and_deleted_rows_in_archived_snapshot() {
    let mut app = mixed_archive_fixture();
    app.wait_for("Still archived")
        .expect("archive snapshot arrived");
    assert!(!app.screen().shows("Older archive"));
    assert!(!app.screen().shows("Newer archive"));
}

#[test]
fn archive_failed_refresh_after_reconnect_hides_stale_rows() {
    let mut app = reconnect_archive_fixture();
    app.wait_for("Older archive")
        .expect("initial archive snapshot");
    app.press_key("ctrl+shift+r")
        .expect("reconnect with a live thread and archive error");
    app.wait_for("Failed to load archived threads.")
        .expect("new session's archive failure");
    assert!(!app.screen().shows("Archive refresh failed"));
    assert!(!app.screen().shows("Older archive"));
    assert!(!app.screen().shows("Newer archive"));
}

#[test]
fn archived_delete_cancels_when_live_shell_restores_the_thread() {
    let mut app = live_change_archive_fixture();
    app.wait_for("Older archive")
        .expect("thread starts archived");
    app.press("role:button[Delete Older archive]")
        .expect("open confirmation");
    app.press_key("ctrl+shift+r")
        .expect("restore outside the archive panel");
    app.wait_for_gone("role:button[Delete Older archive]", nsh_testing::WAIT)
        .expect("restored thread disappears from the archive");
    app.wait_for("Newer archive")
        .expect("unrelated archived row remains");
    app.press("role:button[Confirm]")
        .expect("confirm stale delete");
    let [_, _, _, _, actions] = read_calls(&mut app);
    assert!(
        actions.is_empty(),
        "archive delete reached the live thread: {actions:?}"
    );
    app.wait_for("Connection or selection changed. Review and try again.")
        .expect("an informational refusal");
    assert!(!app.screen().shows("Failed to delete thread"));
}

#[test]
fn archive_row_menu_unarchives_the_selected_thread() {
    let _fixture = super::sh_keys::NSH_FIXTURES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut app = archive_background_fixture();
    app.wait_for("role:group[Newer archive]")
        .expect("archive row");
    let menu_images = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = menu_images.clone();
    app.observe(move |_, batch| {
        use nsh_core::{MountItem, ViewKind};
        use std::sync::atomic::Ordering;
        for item in &batch.items {
            if matches!(
                item,
                MountItem::Create {
                    kind: ViewKind::Canvas | ViewKind::Image,
                    ..
                }
            ) {
                observed.fetch_add(1, Ordering::Relaxed);
            }
        }
    });
    app.right_click("role:group[Newer archive]")
        .expect("open row menu");
    app.wait_for("role:menuitem[Unarchive]")
        .expect("menu is mounted");
    app.wait_for("role:menuitem[Delete]")
        .expect("both actions are mounted");
    assert_eq!(
        menu_images.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "archive menu items are text-only"
    );
    app.press("role:menuitem[Unarchive]")
        .expect("unarchive from menu");
    let [_, _, _, _, actions] = read_calls(&mut app);
    let [restore] = actions.as_slice() else {
        panic!("expected one unarchive command: {actions:?}");
    };
    assert_eq!(restore["type"], "thread.unarchive");
    assert_eq!(restore["threadId"], "newer");
}

#[test]
fn archive_row_menu_deletes_only_after_confirmation() {
    let mut app = archive_background_fixture();
    app.wait_for("role:group[Older archive]")
        .expect("archive row");
    app.right_click("role:group[Older archive]")
        .expect("open row menu");
    app.press("role:menuitem[Delete]")
        .expect("delete from menu");
    app.wait_for("Delete thread \"Older archive\"?")
        .expect("delete asks before sending");
    assert!(read_calls(&mut app)[4].is_empty());
    app.press("role:button[Confirm]").expect("confirm delete");
    let [_, _, _, _, actions] = read_calls(&mut app);
    let [delete] = actions.as_slice() else {
        panic!("expected one delete command: {actions:?}");
    };
    assert_eq!(delete["type"], "thread.delete");
    assert_eq!(delete["threadId"], "older");
}

#[test]
fn archive_error_clears_as_the_session_is_replaced() {
    let mut app = crate::set_scheduled_tasks::reconnect_archive_error_fixture();
    app.wait_for("Loading archived threads")
        .expect("archive request held");
    app.press_key("ctrl+shift+y").expect("fail archive request");
    app.wait_for("Could not load archived threads")
        .expect("first session failed");
    app.press_key("ctrl+shift+r")
        .expect("reconnect and hold the handshake");
    app.wait_for("Loading archived threads")
        .expect("old error clears before the handshake");
    assert!(!app.screen().shows("Could not load archived threads"));
    app.press_key("ctrl+shift+t").expect("resume handshake");
    app.wait_for("Older archive")
        .expect("replacement archive loads");
    assert!(!app.screen().shows("Could not load archived threads"));
}
