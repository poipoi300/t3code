//! A guest reads only the files and images its own share shows, with headers that keep a shared
//! file from running as a page.

use super::*;
use std::path::PathBuf;
use t3_orchestration::api::{CommitGuard, CommitRequest, Decision, EventCommitter};

pub(super) const PNG: &[u8] = b"\x89PNG\r\n\x1a\npixels";
pub(super) const NOW: &str = "2026-11-21T00:00:00.000Z";
pub(super) const SHARED: &str = "thread:shared";
pub(super) const PRIVATE: &str = "thread:private";

pub(super) async fn commit(h: &Harness, events: Vec<Value>) {
    h.runtime
        .events
        .commit(CommitRequest {
            receipt: None,
            decision: Decision {
                events: events
                    .into_iter()
                    .map(|event| serde_json::from_value(event).unwrap())
                    .collect(),
                ..Default::default()
            },
            guard: CommitGuard::None,
        })
        .await
        .unwrap();
}

fn image(id: &str, name: &str, mime: &str) -> Value {
    json!({"type":"image","id":id,"name":name,"mimeType":mime,"sizeBytes":PNG.len()})
}

fn file(id: &str, name: &str, mime: &str) -> Value {
    json!({"type":"file","id":id,"name":name,"mimeType":mime,"sizeBytes":1})
}

/// The owner's message in `thread`, carrying `attachments`.
fn message(thread: &str, id: &str, attachments: Vec<Value>) -> Value {
    json!({"id":format!("event:{id}"),"threadId":thread,"occurredAt":NOW,"type":"message.updated",
        "payload":{"id":id,"threadId":thread,"runId":null,"nodeId":null,"role":"user",
            "text":"Here","attachments":attachments,"streaming":false,"createdBy":"user",
            "creationSource":"web","createdAt":NOW,"updatedAt":NOW}})
}

pub(super) fn turn_item(thread: &str, id: &str, ordinal: u64, fields: Value) -> Value {
    let mut payload = json!({"id":id,"threadId":thread,"runId":null,"nodeId":null,
        "providerThreadId":null,"providerTurnId":null,"nativeItemRef":null,"parentItemId":null,
        "ordinal":ordinal,"status":"completed","title":null,"startedAt":null,"completedAt":null,
        "updatedAt":NOW});
    payload
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    json!({"id":format!("event:{thread}:{id}"),"threadId":thread,"occurredAt":NOW,
        "type":"turn-item.updated","payload":payload})
}

pub(super) fn reply(thread: &str, id: &str, ordinal: u64, text: &str) -> Value {
    turn_item(
        thread,
        id,
        ordinal,
        json!({"type":"assistant_message","messageId":format!("m:{id}"),"text":text,"streaming":false}),
    )
}

pub(super) fn store(h: &Harness, file: &str, bytes: &[u8]) -> PathBuf {
    std::fs::create_dir_all(&h.attachments).unwrap();
    let path = h.attachments.join(file);
    std::fs::write(&path, bytes).unwrap();
    path
}

/// A second share of the same server, on the private thread, with its joined guest.
pub(super) async fn other_share(h: &Harness) -> (String, String) {
    let created = h
        .guest
        .sharing
        .create(t3_contracts::guest_share::GuestShareCreateInput {
            thread_id: ThreadId(PRIVATE.into()),
        })
        .await
        .unwrap()
        .into_inner();
    let response = h
        .http
        .post(format!("{}/api/guest/redeem", h.base))
        .json(&json!({"credential": created.url.0.split_once('#').unwrap().1, "name": "Other"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    (created.share.id.0, cookie)
}

async fn read(
    h: &Harness,
    route: &str,
    share: &str,
    cookie: &str,
    value: &str,
) -> reqwest::Response {
    let key = if route == "attachment" { "id" } else { "path" };
    let mut url: url::Url = format!("{}/api/guest/{route}", h.base).parse().unwrap();
    url.query_pairs_mut()
        .append_pair("share", share)
        .append_pair(key, value);
    h.http
        .get(url)
        .header("cookie", cookie)
        .header("accept-encoding", "identity")
        .send()
        .await
        .unwrap()
}

/// What a browser asks for, read as it was sent.
async fn with_gzip(h: &Harness, path: &str, cookie: &str) -> reqwest::Response {
    reqwest::Client::builder()
        .no_gzip()
        .build()
        .unwrap()
        .get(format!("{}/api/guest/{path}", h.base))
        .header("cookie", cookie)
        .header("accept-encoding", "gzip")
        .send()
        .await
        .unwrap()
}

async fn refused(response: reqwest::Response, reason: &str, what: &str) {
    assert_eq!(response.status(), 403, "{what}");
    assert_eq!(response.headers()["cache-control"], "no-store", "{what}");
    let body = response.json::<Value>().await.unwrap();
    assert_eq!(body["reason"], reason, "{what}");
}

/// The headers every served file carries, then the bytes.
async fn served(
    response: reqwest::Response,
    content_type: &str,
    disposition: Option<&str>,
    bytes: &[u8],
) {
    assert_eq!(response.status(), 200);
    let headers = response.headers().clone();
    assert_eq!(headers["content-type"], content_type);
    assert_eq!(
        headers
            .get("content-disposition")
            .map(|value| value.to_str().unwrap()),
        disposition
    );
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(
        headers["content-security-policy"],
        "default-src 'none'; sandbox"
    );
    assert_eq!(headers["content-length"], bytes.len().to_string());
    assert!(headers.contains_key("etag") && headers.contains_key("last-modified"));
    assert_eq!(response.bytes().await.unwrap(), bytes);
}

#[tokio::test]
async fn a_guest_reads_only_the_files_its_share_shows() {
    let now = chrono::Utc::now().timestamp_millis();
    let clock = Arc::new(ManualClock(std::sync::atomic::AtomicI64::new(now)));
    let h = harness(clock.clone()).await;
    let cookie = redeem(&h).await;
    let html = b"<script>alert(document.cookie)</script>";
    let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>";
    store(&h, "shared-image.png", PNG);
    store(&h, "shared-page.html", html);
    store(&h, "shared-vector.svg", svg);
    store(&h, "private-image.png", PNG);
    store(&h, "unreferenced.png", PNG);
    store(&h, "pending-guest.txt", b"pending");
    // The directory keeps its own sidecars beside the files, as the extracted text of a PDF.
    store(&h, "sidecar.pdf.txt", b"extracted text");
    // A file outside the directory that stored ids and links would reach for.
    let secret = h.attachments.with_file_name("secret.png");
    std::fs::write(&secret, PNG).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&secret, h.attachments.join("linked-image.png")).unwrap();
        std::fs::hard_link(&secret, h.attachments.join("hardlinked-image.png")).unwrap();
    }
    commit(
        &h,
        vec![
            message(
                SHARED,
                "message:shared",
                vec![
                    image("shared-image", "shot.png", "image/png"),
                    file("shared-page", "r\u{e9}sum\u{e9}.html", "text/html"),
                    image("shared-vector", "vector.svg", "image/svg+xml"),
                    image("linked-image", "linked.png", "image/png"),
                    image("hardlinked-image", "hard.png", "image/png"),
                    image("../secret", "secret.png", "image/png"),
                    file("sidecar.pdf", "x.txt", "text/plain"),
                ],
            ),
            message(
                PRIVATE,
                "message:private",
                vec![image("private-image", "private.png", "image/png")],
            ),
        ],
    )
    .await;
    for (guest_message, attachment) in [
        ("dismissed", "dismissed-guest"),
        ("pending", "pending-guest"),
    ] {
        command(
            &h.runtime,
            json!({"type":"thread.guest-message.submit","commandId":format!("submit:{guest_message}"),
                "threadId":SHARED,"shareId":h.id,"guestMessageId":guest_message,"text":"Files",
                "attachments":[file(attachment, "notes.txt", "text/plain")]}),
        )
        .await;
        if guest_message == "dismissed" {
            command(
                &h.runtime,
                json!({"type":"thread.guest-message.dismiss","commandId":"dismiss",
                    "threadId":SHARED,"guestMessageId":guest_message}),
            )
            .await;
        }
    }
    // Dismissal deletes the file; one left behind is still not the guest's to read.
    store(&h, "dismissed-guest.txt", b"dismissed");
    let get = |id: &'static str| read(&h, "attachment", &h.id, &cookie, id);

    served(get("shared-image").await, "image/png", None, PNG).await;
    // Anything but the four image types downloads, so shared HTML or SVG never runs here.
    served(
        get("shared-page").await,
        "application/octet-stream",
        Some("attachment; filename=\"r_sum_.html\"; filename*=UTF-8''r%C3%A9sum%C3%A9.html"),
        html,
    )
    .await;
    served(
        get("shared-vector").await,
        "application/octet-stream",
        Some("attachment; filename=\"vector.svg\""),
        svg,
    )
    .await;
    // A download is sent as it is stored, with its length, to a browser that takes gzip.
    let download = with_gzip(
        &h,
        &format!("attachment?share={}&id=shared-vector", h.id),
        &cookie,
    )
    .await;
    assert!(!download.headers().contains_key("content-encoding"));
    served(
        download,
        "application/octet-stream",
        Some("attachment; filename=\"vector.svg\""),
        svg,
    )
    .await;
    // Everything else is compressed as before.
    let refusal = with_gzip(
        &h,
        &format!("attachment?share={}&id=missing", h.id),
        &cookie,
    )
    .await;
    assert_eq!(refusal.status(), 403);
    assert_eq!(refusal.headers()["content-encoding"], "gzip");
    // A message waiting for the owner shows its own files, as TypeScript's share view does.
    served(
        get("pending-guest").await,
        "application/octet-stream",
        Some("attachment; filename=\"notes.txt\""),
        b"pending",
    )
    .await;

    for id in [
        "private-image",
        "unreferenced",
        "dismissed-guest",
        "../secret",
        "..%2Fsecret",
        // A stored id with a dot would name the sidecar.
        "sidecar.pdf",
        "shared-image.png",
        "./shared-image",
        "missing",
        #[cfg(unix)]
        "linked-image",
        #[cfg(unix)]
        "hardlinked-image",
    ] {
        refused(get(id).await, "unavailable", id).await;
    }
    let no_id = h
        .http
        .get(format!("{}/api/guest/attachment?share={}", h.base, h.id))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(no_id.status(), 400);

    // Each share reads its own thread only, and only with its own cookie.
    let (other, other_cookie) = other_share(&h).await;
    served(
        read(&h, "attachment", &other, &other_cookie, "private-image").await,
        "image/png",
        None,
        PNG,
    )
    .await;
    for id in ["shared-image", "pending-guest"] {
        let response = read(&h, "attachment", &other, &other_cookie, id).await;
        refused(response, "unavailable", id).await;
    }
    let token = other_cookie.split_once('=').unwrap().1;
    for (share, cookie) in [
        (h.id.as_str(), other_cookie.clone()),
        (h.id.as_str(), format!("t3_guest_{}={token}", h.id)),
        (h.id.as_str(), String::new()),
        (other.as_str(), cookie.clone()),
    ] {
        let response = read(&h, "attachment", share, &cookie, "shared-image").await;
        refused(response, "invalid", &cookie).await;
    }

    clock.0.fetch_add(
        t3_contracts::guest_share::GUEST_SHARE_TTL_MS as i64 + 1,
        std::sync::atomic::Ordering::SeqCst,
    );
    refused(get("shared-image").await, "inactive", "expired").await;
    h.finish().await;
}

async fn open_stream(h: &Harness, share: &str, cookie: &str) -> reqwest::Response {
    let mut stream = h
        .http
        .get(format!("{}/api/guest/stream?share={share}", h.base))
        .header("cookie", cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(stream.status(), 200);
    let mut pending = Vec::new();
    assert_eq!(next_event(&mut stream, &mut pending).await["type"], "view");
    assert_eq!(
        next_event(&mut stream, &mut pending).await["item"]["kind"],
        "snapshot"
    );
    stream
}

#[tokio::test]
async fn a_guest_loads_only_the_images_its_replies_show() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let host = tempfile::tempdir().unwrap();
    // The reply names these by their real paths.
    let dir = std::fs::canonicalize(host.path()).unwrap();
    let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
    for name in [
        "shot.png",
        "unshown.png",
        "private.png",
        "code.png",
        "linked.png",
        "asked.png",
    ] {
        std::fs::write(path(name), PNG).unwrap();
    }
    std::fs::write(path("page.png"), b"<html></html>").unwrap();
    std::fs::write(path("vector.svg"), b"<svg/>").unwrap();
    std::fs::create_dir(path("sub")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(path("unshown.png"), path("alias.png")).unwrap();
    let text = format!(
        "![shot]({}) ![page]({}) ![svg]({}) ![alias]({}) `![code]({})` [linked]({})",
        path("shot.png"),
        path("page.png"),
        path("vector.svg"),
        path("alias.png"),
        path("code.png"),
        path("linked.png"),
    );
    commit(
        &h,
        vec![
            reply(SHARED, "reply", 1, &text),
            turn_item(
                SHARED,
                "asked",
                2,
                json!({"type":"user_message","messageId":"asked","inputIntent":"turn_start",
                    "createdBy":"user","creationSource":"web","attachments":[],
                    "text":format!("![mine]({})", path("asked.png"))}),
            ),
            reply(
                PRIVATE,
                "private-reply",
                1,
                &format!("![private]({})", path("private.png")),
            ),
        ],
    )
    .await;
    let get = |value: String| {
        let (h, cookie) = (&h, cookie.clone());
        async move { read(h, "media", &h.id, &cookie, &value).await }
    };

    // Nothing loads before the guest's page was sent the reply that shows it.
    refused(
        get(path("shot.png")).await,
        "unavailable",
        "before the stream",
    )
    .await;
    let stream = open_stream(&h, &h.id, &cookie).await;
    served(get(path("shot.png")).await, "image/png", None, PNG).await;

    let mut denied = vec![
        path("unshown.png"),
        path("private.png"),
        path("code.png"),
        path("linked.png"),
        path("asked.png"),
        path("page.png"),
        path("vector.svg"),
        path("./shot.png"),
        path("sub/../shot.png"),
        path("shot.png/../unshown.png"),
        format!("{}?x", path("shot.png")),
        "shot.png".into(),
        "/etc/passwd".into(),
        format!("/{}", path("shot.png")),
    ];
    if cfg!(unix) {
        denied.push(path("alias.png"));
    }
    for value in denied {
        refused(get(value.clone()).await, "unavailable", &value).await;
    }
    let no_path = h
        .http
        .get(format!("{}/api/guest/media?share={}", h.base, h.id))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(no_path.status(), 400);

    // Another share's replies show its own images only.
    let (other, other_cookie) = other_share(&h).await;
    let other_stream = open_stream(&h, &other, &other_cookie).await;
    served(
        read(&h, "media", &other, &other_cookie, &path("private.png")).await,
        "image/png",
        None,
        PNG,
    )
    .await;
    let response = read(&h, "media", &other, &other_cookie, &path("shot.png")).await;
    refused(response, "unavailable", "another share's image").await;
    let response = read(&h, "media", &h.id, &other_cookie, &path("shot.png")).await;
    refused(response, "invalid", "another share's cookie").await;

    command(
        &h.runtime,
        json!({"type":"thread.guest-share.close","commandId":"close","threadId":SHARED}),
    )
    .await;
    refused(get(path("shot.png")).await, "inactive", "revoked").await;
    let response = read(&h, "attachment", &h.id, &cookie, "any").await;
    refused(response, "inactive", "revoked attachment").await;
    drop((stream, other_stream));
    h.finish().await;
}

#[tokio::test]
async fn an_older_reply_shows_its_image_once_the_guest_pages_back_to_it() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let host = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(host.path()).unwrap();
    let old = dir.join("old.png").to_string_lossy().into_owned();
    std::fs::write(&old, PNG).unwrap();
    let mut events = vec![reply(SHARED, "old", 1, &format!("![old]({old})"))];
    // More user turns than the opening window holds.
    events.extend((2..=26).map(|n| {
        turn_item(
            SHARED,
            &format!("turn-{n}"),
            n,
            json!({"type":"user_message","messageId":format!("turn-{n}"),"inputIntent":"turn_start",
                "createdBy":"user","creationSource":"web","attachments":[],"text":"Next"}),
        )
    }));
    commit(&h, events).await;
    let mut stream = h
        .http
        .get(format!("{}/api/guest/stream?share={}", h.base, h.id))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    let mut pending = Vec::new();
    next_event(&mut stream, &mut pending).await;
    let snapshot = next_event(&mut stream, &mut pending).await;
    let cursor = snapshot["item"]["historyCursor"]
        .as_str()
        .expect("the opening window leaves older turns")
        .to_owned();
    let response = read(&h, "media", &h.id, &cookie, &old).await;
    refused(response, "unavailable", "not sent yet").await;

    let page = h
        .http
        .get(format!("{}/api/guest/history", h.base))
        .query(&[("share", h.id.as_str()), ("cursor", cursor.as_str())])
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(page.status(), 200);
    served(
        read(&h, "media", &h.id, &cookie, &old).await,
        "image/png",
        None,
        PNG,
    )
    .await;
    h.finish().await;
}

#[tokio::test]
async fn a_forked_thread_serves_only_the_files_it_inherited() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    store(&h, "inherited.txt", b"inherited");
    store(&h, "after-fork.txt", b"after");
    // A finished run and the user row it carries a file in.
    let send = |n: u64, attachment: &'static str| {
        let run = format!("run:{n}");
        [
            json!({"id":format!("event:{run}"),"threadId":SHARED,"occurredAt":NOW,"type":"run.created",
                "payload":{"id":run,"threadId":SHARED,"ordinal":n,"providerInstanceId":"devReplay",
                    "modelSelection":{"instanceId":"devReplay","model":"minimal"},
                    "providerThreadId":null,"userMessageId":format!("message:{n}"),
                    "rootNodeId":null,"activeAttemptId":null,"status":"completed",
                    "requestedAt":NOW,"startedAt":NOW,"completedAt":NOW,"checkpointId":null,
                    "contextHandoffId":null}}),
            turn_item(
                SHARED,
                &format!("row:{n}"),
                n,
                json!({"type":"user_message","runId":run,"messageId":format!("message:{n}"),
                    "inputIntent":"turn_start","createdBy":"user","creationSource":"web",
                    "text":"Look","attachments":[file(attachment, "a.txt", "text/plain")]}),
            ),
        ]
    };
    commit(&h, send(1, "inherited").into()).await;
    command(
        &h.runtime,
        json!({"type":"thread.fork","commandId":"fork","sourceThreadId":SHARED,
            "targetThreadId":"thread:fork","sourcePoint":{"type":"run","runId":"run:1"},
            "createdBy":"user","creationSource":"web"}),
    )
    .await;
    commit(&h, send(2, "after-fork").into()).await;
    let created = h
        .guest
        .sharing
        .create(t3_contracts::guest_share::GuestShareCreateInput {
            thread_id: ThreadId("thread:fork".into()),
        })
        .await
        .unwrap()
        .into_inner();
    let response = h
        .http
        .post(format!("{}/api/guest/redeem", h.base))
        .json(&json!({"credential": created.url.0.split_once('#').unwrap().1, "name": "Sam"}))
        .send()
        .await
        .unwrap();
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let share = created.share.id.0;
    served(
        read(&h, "attachment", &share, &cookie, "inherited").await,
        "application/octet-stream",
        Some("attachment; filename=\"a.txt\""),
        b"inherited",
    )
    .await;
    let response = read(&h, "attachment", &share, &cookie, "after-fork").await;
    refused(response, "unavailable", "sent after the fork point").await;
    h.finish().await;
}

#[tokio::test]
async fn a_guest_cannot_load_an_image_its_page_does_not_draw() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let host = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(host.path()).unwrap();
    // `{}` is the image: in each, it stands in a comment, a `<select>` or markup the page hides.
    let cases = [
        // Raw text begins in one kind of tree and not the other, and stays open into the next block.
        "<div><svg><style><b><textarea></style>\n\n<!-- </textarea><img src=\"{}\"> -->",
        "<div><math><style><b><textarea></style>\n\n<!-- </textarea><img src=\"{}\"> -->",
        "<div><svg>\n\n<style><b><textarea></style>\n\n<!-- </textarea><img src=\"{}\"> -->",
        "<div><math>\n\n<style><b><textarea></style>\n\n<!-- </textarea><img src=\"{}\"> -->",
        "<div><svg><style><b><textarea></style>\n\n<select></textarea><img src=\"{}\"></select>",
        "<div><math><style><b><textarea></style>\n\n<select></textarea><img src=\"{}\"></select>",
        "<div><select><style></select><textarea></style>\n\n<!-- </textarea><img src=\"{}\"> -->",
        // TypeScript shows these; the Rust guest page does not.
        "<img hidden src=\"{}\">",
        "<audio><img src=\"{}\"></audio>",
        "[![notes.md]({})](/work/notes.md)",
    ];
    let mut events = Vec::new();
    let mut paths = Vec::new();
    for (index, case) in cases.iter().enumerate() {
        let path = dir.join(format!("hidden{index}.png"));
        std::fs::write(&path, PNG).unwrap();
        let path = path.to_string_lossy().into_owned();
        events.push(reply(
            SHARED,
            &format!("reply{index}"),
            index as u64 + 1,
            &case.replace("{}", &path),
        ));
        paths.push(path);
    }
    let shown = dir.join("shown.png");
    std::fs::write(&shown, PNG).unwrap();
    let shown = shown.to_string_lossy().into_owned();
    events.push(reply(
        SHARED,
        "shown",
        cases.len() as u64 + 1,
        &format!("<div><svg></svg></div>\n\n![shown]({shown})"),
    ));
    commit(&h, events).await;
    let _stream = open_stream(&h, &h.id, &cookie).await;

    served(
        read(&h, "media", &h.id, &cookie, &shown).await,
        "image/png",
        None,
        PNG,
    )
    .await;
    for (case, path) in cases.iter().zip(&paths) {
        refused(
            read(&h, "media", &h.id, &cookie, path).await,
            "unavailable",
            case,
        )
        .await;
    }
    h.finish().await;
}
