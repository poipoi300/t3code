//! `/api/guest/render`: an agent's HTML page for the guest's sandboxed frame, served only from the
//! shared thread's own files and only while the share is open.

use super::media::{PRIVATE, SHARED, commit, other_share, reply, store, turn_item};
use super::*;

pub(super) const PAGE: &[u8] =
    b"<!doctype html><title>Chart</title><script>document.title='ran'</script>";
pub(super) const SEGMENT: &str = "thread-shared";

pub(super) fn html_item(thread: &str, id: &str, attachment: &str) -> Value {
    turn_item(
        thread,
        id,
        1,
        json!({"type":"dynamic_tool","toolName":"html_render","input":{},
            "output":{"htmlRender":{"attachmentId":attachment,"title":"Chart","height":300}}}),
    )
}

/// The page's id and its file: `<thread>-<uuid>-html`, stored as `<id>.html`.
pub(super) fn page(h: &Harness, segment: &str, uuid: &str, bytes: &[u8]) -> String {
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

pub(super) const UUID: &str = "11111111-1111-4111-8111-111111111111";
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
    // The channel bootstraps are spliced in front of the file; the file follows whole.
    let length = headers["content-length"]
        .to_str()
        .unwrap()
        .parse::<usize>()
        .unwrap();
    assert!(length > PAGE.len());
    assert!(!headers.contains_key("content-disposition"));
    assert!(!headers.contains_key("set-cookie"));
    // The guest page frames it, so it is not denied framing.
    assert!(!headers.contains_key("x-frame-options"));
    let body = response.bytes().await.unwrap();
    assert_eq!(body.len(), length);
    // The bootstraps go in right after the doctype; everything after it follows whole.
    let rest = &PAGE[b"<!doctype html>".len()..];
    assert!(
        body.ends_with(rest),
        "the file is served whole after the splice"
    );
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

// ---- A frame that carries no cookie: the page is loaded under a grant. ----
//
// NSH shows a guest page in a `credentialless` frame, which never sends the guest's cookie. The
// guest page, which has the cookie, asks for a grant scoped to one share and one item and puts it
// in the frame's address; every load re-reads the share.

async fn grant(h: &Harness, cookie: &str, share: &str, item: Option<&str>) -> reqwest::Response {
    let mut url: url::Url = format!("{}/api/guest/render-grant", h.base)
        .parse()
        .unwrap();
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

pub(super) async fn minted(h: &Harness, cookie: &str, item: &str) -> String {
    let response = grant(h, cookie, &h.id, Some(item)).await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    response.json::<Value>().await.unwrap()["grant"]
        .as_str()
        .expect("a grant")
        .to_owned()
}

/// A frame's request: no cookie, only the address.
pub(super) async fn frame(h: &Harness, share: &str, item: &str, grant: &str) -> reqwest::Response {
    let mut url: url::Url = format!("{}/api/guest/render", h.base).parse().unwrap();
    url.query_pairs_mut()
        .append_pair("share", share)
        .append_pair("item", item)
        .append_pair("grant", grant);
    h.http
        .get(url)
        .header("accept-encoding", "identity")
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn a_frame_with_no_cookie_loads_the_page_under_a_grant_from_the_guest_page() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let id = page(&h, SEGMENT, UUID, PAGE);
    commit(&h, vec![html_item(SHARED, "item-page", &id)]).await;
    let token = minted(&h, &cookie, "item-page").await;
    let response = frame(&h, &h.id, "item-page", &token).await;
    assert_eq!(response.status(), 200);
    let headers = response.headers().clone();
    assert_eq!(
        headers["content-security-policy"],
        "sandbox allow-scripts; form-action 'none'; frame-src 'none'"
    );
    assert_eq!(headers["cache-control"], "no-store");
    // The address carries the grant: it must not travel on to anything the page links to.
    assert_eq!(headers["referrer-policy"], "no-referrer");
    assert!(!headers.contains_key("set-cookie"));
    h.finish().await;
}

#[tokio::test]
async fn a_grant_is_minted_only_for_a_live_session_and_a_page_of_the_shared_thread() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let own = page(&h, SEGMENT, UUID, PAGE);
    let private = page(&h, "thread-private", OTHER, b"<p>private</p>");
    commit(
        &h,
        vec![
            html_item(SHARED, "item-page", &own),
            html_item(PRIVATE, "item-private", &private),
            reply(SHARED, "item-reply", 3, "text"),
        ],
    )
    .await;
    let (other_id, other_cookie) = other_share(&h).await;
    for (response, what) in [
        (grant(&h, "", &h.id, Some("item-page")).await, "no cookie"),
        (
            grant(&h, "t3_guest_x=forged.token", &h.id, Some("item-page")).await,
            "a forged cookie",
        ),
        (
            grant(&h, &other_cookie, &other_id, Some("item-page")).await,
            "another share's guest",
        ),
        (
            grant(&h, &cookie, &h.id, Some("item-private")).await,
            "an item of another thread",
        ),
        (
            grant(&h, &cookie, &h.id, Some("item-reply")).await,
            "an item that is not a page",
        ),
        (
            grant(&h, &cookie, &h.id, Some("no-such-item")).await,
            "an unknown item",
        ),
    ] {
        assert_eq!(response.status(), 403, "{what}");
        assert_eq!(response.headers()["cache-control"], "no-store", "{what}");
        assert!(!response.text().await.unwrap().contains("grant"), "{what}");
    }
    assert_eq!(grant(&h, &cookie, &h.id, None).await.status(), 400);
    h.finish().await;
}

#[tokio::test]
async fn a_grant_opens_exactly_the_one_page_of_the_one_share_it_was_made_for() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let first = page(&h, SEGMENT, UUID, PAGE);
    let second = page(&h, SEGMENT, OTHER, b"<p>second</p>");
    commit(
        &h,
        vec![
            html_item(SHARED, "item-a", &first),
            html_item(SHARED, "item-b", &second),
        ],
    )
    .await;
    let (other_id, _) = other_share(&h).await;
    let token = minted(&h, &cookie, "item-a").await;
    assert_eq!(frame(&h, &h.id, "item-a", &token).await.status(), 200);
    assert_eq!(
        frame(&h, &h.id, "item-b", &token).await.status(),
        403,
        "another item"
    );
    assert_eq!(
        frame(&h, &other_id, "item-a", &token).await.status(),
        403,
        "another share"
    );
    for (grant, what) in [
        (String::new(), "empty"),
        ("x".into(), "no signature"),
        (format!("{token}x"), "a changed signature"),
        (format!("A{}", &token[1..]), "a changed payload"),
        (format!("{token}.{token}"), "two grants"),
    ] {
        assert_eq!(
            frame(&h, &h.id, "item-a", &grant).await.status(),
            403,
            "{what}"
        );
    }
    // The grant is not a session: no other route takes it, in a cookie or in the address.
    let as_cookie = format!("t3_guest_{}={token}", h.id);
    let url = format!("{}/api/guest/session?share={}", h.base, h.id);
    let response = h
        .http
        .get(&url)
        .header("cookie", as_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    let url = format!("{}/api/guest/session?share={}&grant={token}", h.base, h.id);
    assert_eq!(h.http.get(&url).send().await.unwrap().status(), 403);
    // And a session is not a grant.
    let session = cookie
        .split_once('=')
        .unwrap()
        .1
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    assert_eq!(frame(&h, &h.id, "item-a", &session).await.status(), 403);
    h.finish().await;
}

#[tokio::test]
async fn a_grant_stops_with_the_share_and_after_a_few_minutes() {
    let now = chrono::Utc::now().timestamp_millis();
    let clock = Arc::new(ManualClock(std::sync::atomic::AtomicI64::new(now)));
    let h = harness(clock.clone()).await;
    let cookie = redeem(&h).await;
    let id = page(&h, SEGMENT, UUID, PAGE);
    commit(&h, vec![html_item(SHARED, "item-page", &id)]).await;
    let token = minted(&h, &cookie, "item-page").await;
    // Reloading the frame a little later still works.
    clock
        .0
        .fetch_add(4 * 60 * 1000, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(frame(&h, &h.id, "item-page", &token).await.status(), 200);
    clock
        .0
        .fetch_add(2 * 60 * 1000, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        frame(&h, &h.id, "item-page", &token).await.status(),
        403,
        "past five minutes"
    );
    // A closed share refuses a grant that is still in date, at once.
    let fresh = minted(&h, &cookie, "item-page").await;
    assert_eq!(frame(&h, &h.id, "item-page", &fresh).await.status(), 200);
    command(
        &h.runtime,
        json!({"type":"thread.guest-share.close","commandId":"test:grant-close","threadId":SHARED}),
    )
    .await;
    let response = frame(&h, &h.id, "item-page", &fresh).await;
    assert_eq!(response.status(), 403);
    assert_eq!(
        response.json::<Value>().await.unwrap()["reason"],
        "inactive"
    );
    h.finish().await;
}

#[tokio::test]
async fn a_grant_never_outlives_the_guest_share() {
    let now = chrono::Utc::now().timestamp_millis();
    let clock = Arc::new(ManualClock(std::sync::atomic::AtomicI64::new(now)));
    let h = harness(clock.clone()).await;
    let cookie = redeem(&h).await;
    let id = page(&h, SEGMENT, UUID, PAGE);
    commit(&h, vec![html_item(SHARED, "item-page", &id)]).await;
    // A minute before the share ends: a grant is minted, and refused when the share ends, not five
    // minutes on (the share is read again on every load).
    clock.0.fetch_add(
        t3_contracts::guest_share::GUEST_SHARE_TTL_MS as i64 - 60_000,
        std::sync::atomic::Ordering::SeqCst,
    );
    let token = minted(&h, &cookie, "item-page").await;
    assert_eq!(frame(&h, &h.id, "item-page", &token).await.status(), 200);
    clock
        .0
        .fetch_add(61_000, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(frame(&h, &h.id, "item-page", &token).await.status(), 403);
    h.finish().await;
}

/// What the owner's own asset route splices in: the port handshake NSH's relay needs (height,
/// theme, `ui/open-link`), the removal of the frame's nonce from its address, and the filter that
/// keeps a sibling frame's `postMessage` out. The page's own bytes follow, untouched.
#[tokio::test]
async fn the_page_carries_the_channel_script_nsh_needs_and_the_rest_of_the_file_untouched() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let id = page(&h, SEGMENT, UUID, PAGE);
    commit(&h, vec![html_item(SHARED, "item-page", &id)]).await;
    let token = minted(&h, &cookie, "item-page").await;
    for response in [
        frame(&h, &h.id, "item-page", &token).await,
        render(&h, &cookie, &h.id, Some("item-page")).await,
    ] {
        let length: usize = response.headers()["content-length"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        let body = response.bytes().await.unwrap();
        assert_eq!(body.len(), length, "the declared length is the body's");
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("nshGuestHello"), "no port handshake: {text}");
        assert!(
            text.contains("nsh-guest="),
            "the nonce is never taken out of the address"
        );
        assert!(text.contains("<title>Chart</title>"));
        assert!(text.ends_with("document.title='ran'</script>"), "{text}");
    }
    h.finish().await;
}

#[tokio::test]
async fn head_answers_with_the_headers_and_length_of_get_and_no_body() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let id = page(&h, SEGMENT, UUID, PAGE);
    commit(&h, vec![html_item(SHARED, "item-page", &id)]).await;
    let get = render(&h, &cookie, &h.id, Some("item-page")).await;
    let length = get.headers()["content-length"].clone();
    let mut url: url::Url = format!("{}/api/guest/render", h.base).parse().unwrap();
    url.query_pairs_mut()
        .append_pair("share", &h.id)
        .append_pair("item", "item-page");
    let head = h
        .http
        .head(url.clone())
        .header("cookie", &cookie)
        .header("accept-encoding", "identity")
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), 200);
    assert_eq!(head.headers()["content-length"], length);
    assert_eq!(
        head.headers()["content-security-policy"],
        "sandbox allow-scripts; form-action 'none'; frame-src 'none'"
    );
    assert!(head.bytes().await.unwrap().is_empty());
    // HEAD is not a way round the session.
    assert_eq!(h.http.head(url).send().await.unwrap().status(), 403);
    h.finish().await;
}

#[tokio::test]
async fn a_page_over_the_publish_ceiling_is_refused_without_being_read() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let limit = 25 * 1024 * 1024;
    let at = page(&h, SEGMENT, UUID, &vec![b'a'; limit]);
    let over = page(&h, SEGMENT, OTHER, &vec![b'a'; limit + 1]);
    commit(
        &h,
        vec![
            html_item(SHARED, "item-at", &at),
            html_item(SHARED, "item-over", &over),
        ],
    )
    .await;
    assert_eq!(
        render(&h, &cookie, &h.id, Some("item-at")).await.status(),
        200
    );
    let response = render(&h, &cookie, &h.id, Some("item-over")).await;
    assert_eq!(response.status(), 413);
    assert_eq!(response.headers()["cache-control"], "no-store");
    h.finish().await;
}

/// Turning guest sharing off for the whole server stops a grant that is still in date, and turning
/// it on again lets the same grant through: the grant is not what decides, the live state is.
#[tokio::test]
async fn a_grant_stops_while_guest_sharing_is_turned_off() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let id = page(&h, SEGMENT, UUID, PAGE);
    commit(&h, vec![html_item(SHARED, "item-page", &id)]).await;
    let token = minted(&h, &cookie, "item-page").await;
    assert_eq!(frame(&h, &h.id, "item-page", &token).await.status(), 200);
    let set = |enabled: bool| {
        let settings = serde_json::from_value(json!({"guestSharingEnabled": enabled})).unwrap();
        let threads = h.threads.clone();
        async move { threads.settings.update(&settings).await.unwrap() }
    };
    set(false).await;
    assert_eq!(
        frame(&h, &h.id, "item-page", &token).await.status(),
        403,
        "sharing off"
    );
    set(true).await;
    assert_eq!(
        frame(&h, &h.id, "item-page", &token).await.status(),
        200,
        "sharing on again"
    );
    h.finish().await;
}
