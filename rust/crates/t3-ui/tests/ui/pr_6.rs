//! Lane 24 (P08/G08): the change breakdown stat, the GitHub app access notice and the
//! pickers' permission reasons, through the real app and a paired localhost server.
use crate::{
    pr_1::{answer, entry},
    pr_2::{app_at, detail},
    support::{DESKTOP, PHONE},
};
use futures::FutureExt;
use nsh_core::prelude::*;
use nsh_engine::Root;
use nsh_testing::Headless;
use serde_json::{Value, json};
use std::{cell::RefCell, collections::VecDeque, rc::Rc, time::Duration};
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    testing::{CallKind, environment::FakeEnvironment},
};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;
use t3_ui::{
    runtime::{Rt, host::Choice},
    state::nav::Route,
};

const BREAKDOWN: &str = "pullRequests.changeBreakdown";
const ACCESS: &str = "sourceControl.appAccess";

/// Breakdown replies a fixture holds until f10.
type Held = Rc<RefCell<VecDeque<futures::channel::oneshot::Sender<Result<Value, Value>>>>>;

fn breakdown() -> Value {
    json!({
        "code": {"additions": 1200, "deletions": 0},
        "tests": {"additions": 34, "deletions": 0},
        "mocks": {"additions": 0, "deletions": 0},
        "generated": {"additions": 0, "deletions": 0},
        "docs": {"additions": 0, "deletions": 0},
    })
}

fn fixture(server: FakeEnvironment, spawner: Spawner, client_label: &'static str) -> AnyElement {
    // Held breakdown replies; f10 answers the oldest.
    let held: Held = Rc::default();
    fixture_with(server, spawner, client_label, held)
}

fn fixture_with(
    server: FakeEnvironment,
    spawner: Spawner,
    client_label: &'static str,
    held: Held,
) -> AnyElement {
    on_key("f10", move |_| {
        if let Some(reply) = held.borrow_mut().pop_front() {
            let _ = reply.send(Ok(breakdown()));
        }
    });
    let store = ClientStore::default();
    let platform = server.platform();
    let host = platform.fake.clone();
    let client = ClientRuntime::new(
        platform,
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let pair = client.pair(server.pairing());
    spawner(
        async move {
            pair.await.expect("pair");
        }
        .boxed_local(),
    );
    let observed = signal(String::new());
    on_key("f9", move |_| {
        observed.set(format!(
            "observed: {}",
            json!({
                "breakdown": server.calls(BREAKDOWN),
                "access": server.calls(ACCESS),
                "opened": host.opened_urls(),
            })
        ));
    });
    view()
        .w_full()
        .h_full()
        .child(text(client_label))
        .child(text(move || observed.get()))
        .child(view().flex_1().min_h(px(0.)).child(t3_ui::app::app_tree(
            Rt::new(store, Rc::new(client.clone()), Choice::Client),
            Route::PullRequests,
            move || t3_ui::app::provide_client_services(&client),
        )))
        .into_element()
}

fn spawner_here() -> Spawner {
    let owner = Owner::current();
    Rc::new(move |future| {
        owner.run(|| {
            spawn(future);
        })
    })
}

#[component]
fn ListFixture() -> impl IntoElement {
    let spawner = spawner_here();
    let server = FakeEnvironment::new("forge", spawner.clone());
    server.set_permissions(&["orchestration:read"]);
    server.register(BREAKDOWN, CallKind::Unary);
    // A second answer for a refresh.
    for _ in 0..2 {
        server.reply(
            "pullRequests.list",
            Ok(answer(vec![
                entry(14, "Sized change", "open", 1234),
                entry(15, "Empty change", "open", 0),
                entry(16, "Larger change", "open", 5000),
            ])),
        );
        server.reply(BREAKDOWN, Ok(breakdown()));
    }
    fixture(server, spawner, "List fixture")
}

/// Six sized rows whose breakdown replies wait for f10.
#[component]
fn BurstFixture() -> impl IntoElement {
    let spawner = spawner_here();
    let server = FakeEnvironment::new("forge", spawner.clone());
    server.set_permissions(&["orchestration:read"]);
    server.register(BREAKDOWN, CallKind::Unary);
    let rows = (1..=6)
        .map(|number| entry(number, &format!("Change {number}"), "open", 100 + number))
        .collect::<Vec<_>>();
    for _ in 0..2 {
        server.reply("pullRequests.list", Ok(answer(rows.clone())));
    }
    let held = Rc::new(RefCell::new(
        (0..8).map(|_| server.defer_reply(BREAKDOWN)).collect(),
    ));
    fixture_with(server, spawner, "Burst fixture", held)
}

#[component]
fn DetailFixture() -> impl IntoElement {
    let spawner = spawner_here();
    let server = FakeEnvironment::new("forge", spawner.clone());
    server.set_permissions(&["orchestration:read", "source-control:write"]);
    for tag in [BREAKDOWN, ACCESS, "pullRequests.activity"] {
        server.register(tag, CallKind::Unary);
    }
    server.edit_config(|config| {
        config["settings"]["sourceControlHosts"]["github"] =
            json!({"signIns": {"github.com": "••••••"}});
    });
    server.reply(
        "pullRequests.list",
        Ok(answer(vec![entry(14, "List title", "open", 0)])),
    );
    let mut sized = detail();
    sized["additions"] = json!(1234);
    sized["capabilities"]["reviewers"] = json!({"request": true, "listCandidates": true});
    sized["viewerPermissions"]["requestReviewers"] = json!(false);
    sized["capabilities"]["labels"] = json!(true);
    sized["viewerPermissions"]["labels"] = json!(false);
    for _ in 0..3 {
        server.reply("pullRequests.detail", Ok(sized.clone()));
        server.reply("pullRequests.linkedThreads", Ok(json!({"threads": []})));
    }
    server.reply(BREAKDOWN, Ok(breakdown()));
    server.reply(ACCESS, Ok(json!({"status": "not-covered"})));
    fixture(server, spawner, "Detail fixture")
}

fn observed(app: &mut Headless) -> Value {
    app.settle();
    app.press_key("f9").expect("read the fixture");
    let line = app
        .screen()
        .texts()
        .into_iter()
        .find(|text| text.starts_with("observed: "))
        .map(str::to_owned)
        .expect("observed line");
    serde_json::from_str(line.trim_start_matches("observed: ")).expect("observed json")
}

fn reference() -> Value {
    json!({"projectId": "project", "host": "github.com", "repository": "team/widget", "number": 14})
}

/// In the list the split is read on the first hover, once, and a row without changed lines
/// shows no stat.
fn list_breakdown(window: (f32, f32)) {
    let mut app = app_at(window, Root::of::<ListFixture>());
    app.wait_for("Sized change").expect("the list");
    app.wait_for("role:button[+1,234 -0]")
        .expect("the row's stat");
    assert!(
        !app.screen()
            .matches("role:button[+0 -0]")
            .expect("selector"),
        "a row without changed lines shows no stat"
    );
    assert_eq!(
        observed(&mut app)["breakdown"],
        json!([]),
        "nothing read yet"
    );
    app.hover("role:button[+1,234 -0]").expect("hover the stat");
    app.wait_for_within("Tests", Duration::from_secs(5))
        .expect("the split");
    for line in ["Code", "+1,200", "+34", "Total"] {
        assert!(app.screen().shows(line), "{line}");
    }
    assert!(
        !app.screen().shows("Mocks"),
        "kinds without changes stay hidden"
    );
    app.hover("role:button[Open pull request #14]")
        .expect("leave the stat");
    app.hover("role:button[+1,234 -0]").expect("hover again");
    assert_eq!(observed(&mut app)["breakdown"], json!([reference()]));
}

#[test]
fn desktop_list_reads_the_breakdown_on_first_hover() {
    list_breakdown(DESKTOP);
}

/// A phone has no hover: focusing the stat (a press) is the intent that reads the split.
#[test]
fn phone_list_reads_the_breakdown_when_the_stat_is_pressed() {
    let mut app = app_at(PHONE, Root::of::<ListFixture>());
    app.wait_for("Sized change").expect("the list");
    app.wait_for("role:button[+1,234 -0]")
        .expect("the row's stat");
    assert_eq!(
        observed(&mut app)["breakdown"],
        json!([]),
        "nothing read yet"
    );
    app.press("role:button[+1,234 -0]").expect("press the stat");
    app.wait_for_within("Total", Duration::from_secs(5))
        .expect("the split shows");
    app.press("role:button[+1,234 -0]").expect("press again");
    assert_eq!(observed(&mut app)["breakdown"], json!([reference()]));
}

fn numbers(app: &mut Headless) -> Vec<u64> {
    observed(app)["breakdown"]
        .as_array()
        .expect("breakdown calls")
        .iter()
        .map(|call| call["number"].as_u64().expect("number"))
        .collect()
}

/// The list's breakdowns outlive a rebuild: after a re-sort the row's split is still there,
/// and hovering it again reads nothing.
#[test]
fn a_re_sorted_list_keeps_the_breakdown_it_read() {
    let mut app = app_at(DESKTOP, Root::of::<ListFixture>());
    app.wait_for("role:button[+1,234 -0]")
        .expect("the row's stat");
    app.hover("role:button[+1,234 -0]").expect("hover the stat");
    app.wait_for_within("Tests", Duration::from_secs(5))
        .expect("the split");
    app.press("role:button[Sort pull requests]")
        .expect("sort menu");
    app.press("Largest shown").expect("size sort");
    app.settle();
    app.hover("role:button[+1,234 -0]")
        .expect("hover the re-sorted row");
    app.wait_for_within("Tests", Duration::from_secs(5))
        .expect("the split, already read");
    assert_eq!(numbers(&mut app), [14]);
}

/// Refresh drops the read splits, as the web's `refreshTrigger`, and the next hover reads again.
#[test]
fn refreshing_the_list_reads_the_breakdown_again() {
    let mut app = app_at(DESKTOP, Root::of::<ListFixture>());
    app.wait_for("role:button[+1,234 -0]")
        .expect("the row's stat");
    app.hover("role:button[+1,234 -0]").expect("hover the stat");
    app.wait_for_within("Tests", Duration::from_secs(5))
        .expect("the split");
    app.press("role:button[Refresh pull requests]")
        .expect("refresh");
    app.settle();
    app.hover("role:button[+1,234 -0]")
        .expect("hover after the refresh");
    app.wait_for_within("Tests", Duration::from_secs(5))
        .expect("the split, read again");
    assert_eq!(numbers(&mut app), [14, 14]);
}

/// Hovering down a long list keeps at most four reads on the wire, one per pull request; the
/// rest wait their turn.
#[test]
fn hovering_many_rows_keeps_few_breakdown_reads_in_flight() {
    let mut app = app_at(DESKTOP, Root::of::<BurstFixture>());
    app.wait_for("role:button[+106 -0]").expect("the rows");
    for number in 1..=6 {
        app.hover(&format!("role:button[+{} -0]", 100 + number))
            .expect("hover a stat");
    }
    app.hover("role:button[+101 -0]")
        .expect("hover the first again");
    assert_eq!(numbers(&mut app), [1, 2, 3, 4]);
    app.press_key("f10").expect("answer the first");
    assert_eq!(numbers(&mut app), [1, 2, 3, 4, 5]);
    for _ in 0..4 {
        app.press_key("f10").expect("answer another");
    }
    assert_eq!(numbers(&mut app), [1, 2, 3, 4, 5, 6]);
}

/// A reply to a read from before a refresh never lands: the row waits for its new read.
#[test]
fn a_reply_from_before_a_refresh_is_dropped() {
    let mut app = app_at(DESKTOP, Root::of::<BurstFixture>());
    app.wait_for("role:button[+101 -0]").expect("the rows");
    app.hover("role:button[+101 -0]").expect("hover the stat");
    app.press("role:button[Refresh pull requests]")
        .expect("refresh");
    app.settle();
    app.hover("role:button[+101 -0]")
        .expect("hover after the refresh");
    app.wait_for_within("Loading breakdown", Duration::from_secs(5))
        .expect("the new read is pending");
    app.press_key("f10").expect("answer the old read");
    app.settle();
    assert!(app.screen().shows("Loading breakdown"));
    assert!(!app.screen().shows("Total"), "the old reply landed");
    app.press_key("f10").expect("answer the new read");
    app.wait_for_within("Total", Duration::from_secs(5))
        .expect("the new reply");
    assert_eq!(numbers(&mut app), [1, 1]);
}

fn open_detail(window: (f32, f32)) -> Headless {
    let mut app = app_at(window, Root::of::<DetailFixture>());
    app.wait_for("List title").expect("the list");
    app.press("role:button[Open pull request #14]")
        .expect("open the PR");
    app.wait_for("Selected detail from host")
        .expect("the detail");
    app
}

/// A view of one pull request reads the split before the hover.
#[test]
fn the_detail_reads_its_breakdown_eagerly() {
    let mut app = open_detail(DESKTOP);
    app.wait_for("role:button[+1,234 -0]").expect("the stat");
    assert_eq!(observed(&mut app)["breakdown"], json!([reference()]));
    app.hover("role:button[+1,234 -0]").expect("hover the stat");
    app.wait_for_within("Total", Duration::from_secs(5))
        .expect("the split, already read");
    assert_eq!(
        observed(&mut app)["breakdown"].as_array().map(Vec::len),
        Some(1)
    );
}

/// SourceControlAppAccessNotice: asked only of a server signed in with the app, it names the
/// owner and opens the app's installation page.
#[test]
fn the_detail_says_when_the_app_does_not_reach_the_repository() {
    let mut app = open_detail(DESKTOP);
    app.wait_for(
        "T3 Code for GitHub isn't installed on team, so requests here use your own GitHub login and its lower rate limit.",
    )
    .expect("the notice");
    app.press("role:button[Install on team]").expect("install");
    let seen = observed(&mut app);
    assert_eq!(
        seen["access"],
        json!([{"provider": "github", "host": "github.com", "repository": "team/widget"}])
    );
    assert_eq!(
        seen["opened"],
        json!(["https://github.com/apps/t3-code-for-github/installations/new"])
    );
}

/// PullRequestCandidatePicker without the permission: an inert trigger whose tooltip says why.
#[test]
fn pickers_say_which_permission_they_need() {
    let mut app = open_detail(DESKTOP);
    app.wait_for("role:button[Request a review]")
        .expect("the reviewer picker");
    for (trigger, reason) in [
        (
            "role:button[Request a review]",
            "Asking someone to review needs write access on this repository",
        ),
        (
            "role:button[Change labels]",
            "Changing labels needs triage access on this repository",
        ),
    ] {
        assert!(
            !app.screen().enabled(trigger).expect("mounted"),
            "{trigger} is inert"
        );
        app.hover(trigger).expect("hover the trigger");
        app.wait_for_within(reason, Duration::from_secs(5))
            .expect("the reason");
    }
}
