//! `/api/guest/render`: an agent's HTML page for the guest's sandboxed frame, served only from the
//! shared thread's own files and only while the share is open.

use super::media::{PRIVATE, SHARED, commit, other_share, reply, store, turn_item};
use super::*;

const PAGE: &[u8] = b"<!doctype html><title>Chart</title><script>document.title='ran'</script>";
const SEGMENT: &str = "thread-shared";

fn html_item(thread: &str, id: &str, attachment: &str) -> Value {
    turn_item(
        thread,
        id,
        1,
        json!({"type":"dynamic_tool","toolName":"html_render","input":{},
            "output":{"htmlRender":{"attachmentId":attachment,"title":"Chart","height":300}}}),
    )
}

/// The page's id and its file: `<thread>-<uuid>-html`, stored as `<id>.html`.
fn page(h: &Harness, segment: &str, uuid: &str, bytes: &[u8]) -> String {
    let id = format!("{segment}-{uuid}-html");
    store(h, &format!("{id}.html"), bytes);
    id
}

async fn render(h: &Harness, cookie: &str, share: &str, item: Option<&str>) -> reqwest::Response {
    let mut url: url::Url = format!("{}/api/guest/render", h.base).parse().unwrap();
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("share", share);
        if let Some(item) = item {
            query.append_pair("item", item);
        }
    }
    h.http
        .get(url)
        .header("cookie", cookie)
        .header("accept-encoding", "identity")
        .send()
        .await
        .unwrap()
}

async fn refused(response: reqwest::Response, status: u16, reason: &str, what: &str) {
    assert_eq!(response.status(), status, "{what}");
    assert_eq!(response.headers()["cache-control"], "no-store", "{what}");
    assert_eq!(
        response.json::<Value>().await.unwrap()["reason"],
        reason,
        "{what}"
    );
}

const UUID: &str = "11111111-1111-4111-8111-111111111111";
const OTHER: &str = "22222222-2222-4222-8222-222222222222";

#[tokio::test]
async fn a_guest_loads_the_html_its_thread_published_in_a_sandbox() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let id = page(&h, SEGMENT, UUID, PAGE);
    commit(&h, vec![html_item(SHARED, "item-page", &id)]).await;

    let response = render(&h, &cookie, &h.id, Some("item-page")).await;
    assert_eq!(response.status(), 200);
    let headers = response.headers().clone();
    assert_eq!(headers["content-type"], "text/html; charset=utf-8");
    // Scripts run in an opaque origin: no cookies, no storage, no calls to the guest routes as the
    // guest. No form, popup or nested frame can carry the page out of it.
    assert_eq!(
        headers["content-security-policy"],
        "sandbox allow-scripts; form-action 'none'; frame-src 'none'"
    );
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!(headers["content-length"], PAGE.len().to_string());
    assert!(!headers.contains_key("content-disposition"));
    assert!(!headers.contains_key("set-cookie"));
    // The guest page frames it, so it is not denied framing.
    assert!(!headers.contains_key("x-frame-options"));
    assert_eq!(response.bytes().await.unwrap(), PAGE);
    h.finish().await;
}

#[tokio::test]
async fn the_sandbox_has_no_way_to_keep_the_guests_origin() {
    // The header is what makes the page's origin opaque; `allow-same-origin` or a missing
    // `sandbox` would hand the guest's cookie and routes to the agent's script.
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let id = page(&h, SEGMENT, UUID, PAGE);
    commit(&h, vec![html_item(SHARED, "item-page", &id)]).await;
    let response = render(&h, &cookie, &h.id, Some("item-page")).await;
    let policy = response.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .to_owned();
    let tokens: Vec<_> = policy.split([';', ' ']).filter(|t| !t.is_empty()).collect();
    assert_eq!(tokens[0], "sandbox");
    assert!(!tokens.contains(&"allow-same-origin"), "{policy}");
    assert!(!tokens.contains(&"allow-top-navigation"), "{policy}");
    assert!(
        !tokens.contains(&"allow-popups-to-escape-sandbox"),
        "{policy}"
    );
    h.finish().await;
}

#[tokio::test]
async fn render_serves_only_a_page_of_the_shared_thread() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let own = page(&h, SEGMENT, UUID, PAGE);
    // A page of the owner's other thread, with its file in the same directory.
    let private = page(&h, "thread-private", OTHER, b"<p>private</p>");
    // A page this thread's item names but another thread's file.
    let foreign = format!("thread-private-{UUID}-html");
    store(&h, &format!("{foreign}.html"), b"<p>stolen</p>");
    commit(
        &h,
        vec![
            html_item(SHARED, "item-own", &own),
            html_item(PRIVATE, "item-private", &private),
            html_item(SHARED, "item-foreign", &foreign),
            html_item(SHARED, "item-missing", &format!("{SEGMENT}-{OTHER}-html")),
            html_item(SHARED, "item-traversal", "../secret"),
            reply(SHARED, "item-reply", 3, "text"),
            turn_item(
                SHARED,
                "item-other-tool",
                4,
                json!({"type":"dynamic_tool","toolName":"web_search","input":{},
                    "output":{"htmlRender":{"attachmentId":own,"title":"x","height":300}}}),
            ),
            turn_item(
                SHARED,
                "item-failed",
                5,
                json!({"type":"dynamic_tool","toolName":"html_render","input":{},
                    "output":{"isError":true,"htmlRender":{"attachmentId":own,"title":"x","height":300}}}),
            ),
        ],
    )
    .await;
    let own_page = render(&h, &cookie, &h.id, Some("item-own")).await;
    assert_eq!(own_page.status(), 200);
    for (item, what) in [
        ("item-private", "an item of another thread"),
        (
            "item-foreign",
            "another thread's page named by this thread's item",
        ),
        ("item-missing", "a page whose file is gone"),
        ("item-traversal", "a path in place of an id"),
        ("item-reply", "an item that is not a tool call"),
        ("item-other-tool", "a tool that does not publish pages"),
        ("item-failed", "a failed tool call"),
        ("no-such-item", "an unknown item"),
    ] {
        refused(
            render(&h, &cookie, &h.id, Some(item)).await,
            403,
            "unavailable",
            what,
        )
        .await;
    }
    refused(
        render(&h, &cookie, &h.id, None).await,
        400,
        "invalid",
        "no item",
    )
    .await;
    refused(
        render(&h, &cookie, &h.id, Some("")).await,
        400,
        "invalid",
        "an empty item",
    )
    .await;
    h.finish().await;
}

#[tokio::test]
async fn render_never_follows_a_link_out_of_the_attachments() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let secret = h.attachments.with_file_name("secret.html");
    std::fs::write(&secret, b"<p>secret</p>").unwrap();
    std::fs::create_dir_all(&h.attachments).unwrap();
    let linked = format!("{SEGMENT}-{UUID}-html");
    let hard = format!("{SEGMENT}-{OTHER}-html");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&secret, h.attachments.join(format!("{linked}.html"))).unwrap();
        std::fs::hard_link(&secret, h.attachments.join(format!("{hard}.html"))).unwrap();
    }
    commit(
        &h,
        vec![
            html_item(SHARED, "item-link", &linked),
            html_item(SHARED, "item-hard", &hard),
        ],
    )
    .await;
    for item in ["item-link", "item-hard"] {
        refused(
            render(&h, &cookie, &h.id, Some(item)).await,
            403,
            "unavailable",
            item,
        )
        .await;
    }
    h.finish().await;
}

#[tokio::test]
async fn render_needs_this_shares_cookie_on_every_load() {
    let now = chrono::Utc::now().timestamp_millis();
    let clock = Arc::new(ManualClock(std::sync::atomic::AtomicI64::new(now)));
    let h = harness(clock.clone()).await;
    let cookie = redeem(&h).await;
    let id = page(&h, SEGMENT, UUID, PAGE);
    commit(&h, vec![html_item(SHARED, "item-page", &id)]).await;
    let (other_id, other_cookie) = other_share(&h).await;

    refused(
        render(&h, "", &h.id, Some("item-page")).await,
        403,
        "invalid",
        "no cookie",
    )
    .await;
    refused(
        render(&h, "t3_guest_x=forged.token", &h.id, Some("item-page")).await,
        403,
        "invalid",
        "a forged cookie",
    )
    .await;
    // Another share's guest, under its own cookie name or this share's.
    refused(
        render(&h, &other_cookie, &other_id, Some("item-page")).await,
        403,
        "unavailable",
        "another share's guest",
    )
    .await;
    let renamed = other_cookie.replace(
        &format!("t3_guest_{other_id}"),
        &format!("t3_guest_{}", h.id),
    );
    refused(
        render(&h, &renamed, &h.id, Some("item-page")).await,
        403,
        "invalid",
        "another share's token under this share's name",
    )
    .await;

    // Open: served. Closed: refused at once, though the same cookie loaded it a moment ago.
    assert_eq!(
        render(&h, &cookie, &h.id, Some("item-page")).await.status(),
        200
    );
    command(
        &h.runtime,
        json!({"type":"thread.guest-share.close","commandId":"test:render-close","threadId":SHARED}),
    )
    .await;
    refused(
        render(&h, &cookie, &h.id, Some("item-page")).await,
        403,
        "inactive",
        "a closed share",
    )
    .await;
    h.finish().await;
}

#[tokio::test]
async fn render_stops_when_the_guest_expires() {
    let now = chrono::Utc::now().timestamp_millis();
    let clock = Arc::new(ManualClock(std::sync::atomic::AtomicI64::new(now)));
    let h = harness(clock.clone()).await;
    let cookie = redeem(&h).await;
    let id = page(&h, SEGMENT, UUID, PAGE);
    commit(&h, vec![html_item(SHARED, "item-page", &id)]).await;
    assert_eq!(
        render(&h, &cookie, &h.id, Some("item-page")).await.status(),
        200
    );
    clock.0.fetch_add(
        t3_contracts::guest_share::GUEST_SHARE_TTL_MS as i64 + 1,
        std::sync::atomic::Ordering::SeqCst,
    );
    refused(
        render(&h, &cookie, &h.id, Some("item-page")).await,
        403,
        "inactive",
        "an expired guest",
    )
    .await;
    h.finish().await;
}
