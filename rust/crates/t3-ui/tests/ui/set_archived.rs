//! Archived thread settings interactions over the live client.

use crate::set_scheduled_tasks::{error_fixture, read_calls, start};

#[test]
fn groups_archives_and_restores_or_deletes_with_confirmation() {
    let mut app = start(true, false);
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
    assert!(!app.screen().shows("No archived threads"));
}
