//! Standalone archive interactions through the production screen entry point.

use crate::set_scheduled_tasks::{read_calls, standalone_archive_fixture};

#[test]
fn standalone_archive_row_menu_is_keyboard_accessible() {
    let mut app = standalone_archive_fixture();
    app.wait_for("role:group[Newer archive]")
        .expect("standalone archive row");
    for _ in 0..64 {
        app.press_key("tab").expect("move keyboard focus");
        app.press_key("shift+f10").expect("request context menu");
        if app.screen().matches("role:menuitem[Unarchive]") == Ok(true) {
            break;
        }
    }
    app.wait_for("role:menuitem[Unarchive]")
        .expect("keyboard opens row menu");
    app.press_key("enter").expect("choose focused Unarchive");
    let [_, _, _, _, actions] = read_calls(&mut app);
    let [restore] = actions.as_slice() else {
        panic!("expected one unarchive command: {actions:?}");
    };
    assert_eq!(restore["type"], "thread.unarchive");
    assert_eq!(restore["threadId"], "newer");
}

#[test]
fn standalone_archive_confirmation_refuses_after_reconnect() {
    let mut app = standalone_archive_fixture();
    app.wait_for("role:group[Older archive]")
        .expect("original archive row");
    app.right_click("role:group[Older archive]")
        .expect("open archive menu");
    app.press("role:menuitem[Delete]").expect("ask to delete");
    app.wait_for("Delete thread \"Older archive\"?")
        .expect("original confirmation");
    app.press_key("ctrl+shift+r")
        .expect("reconnect during confirmation");
    app.wait_for("Reconnected archive")
        .expect("same archived thread in replacement session");
    app.press("role:button[Confirm]")
        .expect("answer stale confirmation");
    app.wait_for("Connection or selection changed. Review and try again.")
        .expect("confirmation refused");
    assert!(
        read_calls(&mut app)[4].is_empty(),
        "stale action dispatched"
    );
}
