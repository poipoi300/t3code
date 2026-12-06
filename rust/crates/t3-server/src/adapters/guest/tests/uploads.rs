//! A guest's files over the real `/api/guest/messages` route: every limit at its edge and one
//! past it, hostile multipart bodies, dead sessions, and what a refused upload leaves behind.

use super::*;
use std::{collections::BTreeSet, path::PathBuf};
use t3_contracts::{
    chat_attachment::ChatAttachment,
    guest_share::{GUEST_MESSAGE_MAX_ATTACHMENT_BYTES, GUEST_MESSAGE_MAX_LENGTH},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PNG: &[u8] = b"\x89PNG\r\n\x1a\npixels";
const BOUNDARY: &str = "----t3guestboundary";
const TEN_MIB: usize = GUEST_MESSAGE_MAX_ATTACHMENT_BYTES as usize;

/// One part of a multipart body, as the bytes it is sent as.
struct Part {
    headers: Vec<Vec<u8>>,
    body: Vec<u8>,
}

fn field(name: &str, value: &str) -> Part {
    Part {
        headers: vec![format!("Content-Disposition: form-data; name=\"{name}\"").into()],
        body: value.as_bytes().to_vec(),
    }
}

/// A `file` part with the filename as raw bytes, so a name can hold what a browser never sends.
fn upload(filename: &[u8], content_type: &str, body: &[u8]) -> Part {
    let mut disposition = b"Content-Disposition: form-data; name=\"file\"; filename=\"".to_vec();
    disposition.extend_from_slice(filename);
    disposition.push(b'"');
    Part {
        headers: vec![
            disposition,
            format!("Content-Type: {content_type}").into_bytes(),
        ],
        body: body.to_vec(),
    }
}

fn file(name: &str, content_type: &str, body: &[u8]) -> Part {
    upload(name.as_bytes(), content_type, body)
}

fn encode(parts: &[Part]) -> Vec<u8> {
    let mut out = Vec::new();
    for part in parts {
        out.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
        for header in &part.headers {
            out.extend_from_slice(header);
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(&part.body);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    out
}

fn form(h: &Harness, text: &str, files: Vec<Part>) -> Vec<Part> {
    let mut parts = vec![field("shareId", &h.id), field("text", text)];
    parts.extend(files);
    parts
}

fn multipart_type() -> String {
    format!("multipart/form-data; boundary={BOUNDARY}")
}

async fn post_as(h: &Harness, cookie: &str, share: &str, body: Vec<u8>) -> reqwest::Response {
    h.http
        .post(format!("{}/api/guest/messages?share={share}", h.base))
        .header("cookie", cookie)
        .header("content-type", multipart_type())
        .body(body)
        .send()
        .await
        .unwrap()
}

async fn post(h: &Harness, cookie: &str, parts: &[Part]) -> reqwest::Response {
    post_as(h, cookie, &h.id, encode(parts)).await
}

/// The refusal a guest is shown: status, `{reason, message}`, never cached.
async fn refusal(response: reqwest::Response, status: u16, reason: &str, message: &str) {
    assert_eq!(response.status(), status, "{reason}");
    assert_eq!(response.headers()["cache-control"], "no-store");
    let body = response.json::<Value>().await.unwrap();
    assert_eq!(body, json!({"reason": reason, "message": message}));
}

const TOO_MANY: &str = "Attach up to 4 files to a message.";
const TOO_LARGE: &str = "Attached files can total up to 10 MB per message.";
const UNSUPPORTED: &str = "This file cannot be attached. Images must be PNG, JPEG, GIF, or WebP.";
const EMPTY: &str = "Write a message or attach a file.";
const INVALID: &str = "The request was not valid.";

/// One request on a raw socket: the head, then the body in pieces while the answer is read
/// concurrently. A refusal that is sent before the body ends comes with a closed connection, which
/// a client library reports as a failed read; this keeps what arrived.
async fn exchange(h: &Harness, head: String, pieces: Vec<Vec<u8>>) -> String {
    let addr = h.base.trim_start_matches("http://").to_owned();
    let socket = tokio::net::TcpStream::connect(&addr).await.unwrap();
    let (mut reader, mut writer) = socket.into_split();
    let read = tokio::spawn(async move {
        let mut seen = Vec::new();
        let mut chunk = vec![0u8; 16 * 1024];
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) => break,
                Ok(count) => seen.extend_from_slice(&chunk[..count]),
                Err(_) => break,
            }
        }
        seen
    });
    let _ = writer.write_all(head.as_bytes()).await;
    for piece in pieces {
        if writer.write_all(&piece).await.is_err() {
            break;
        }
    }
    // No half-close: a server that sees the client stop writing drops the connection unanswered.
    let seen = tokio::time::timeout(Duration::from_secs(10), read)
        .await
        .unwrap()
        .unwrap();
    String::from_utf8_lossy(&seen).into_owned()
}

fn head(h: &Harness, cookie: &str, length: Option<usize>) -> String {
    let framing = match length {
        Some(length) => format!("Content-Length: {length}"),
        None => "Transfer-Encoding: chunked".to_owned(),
    };
    format!(
        "POST /api/guest/messages?share={} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Type: {}\r\n{framing}\r\nCookie: {cookie}\r\n\r\n",
        h.id,
        h.base.trim_start_matches("http://"),
        multipart_type(),
    )
}

/// A form posted over a raw socket, answered with its status and `{reason}`; for refusals that
/// come before the body ends, which a client library can lose to the closing connection.
async fn post_raw(h: &Harness, cookie: &str, parts: &[Part]) -> (u16, String) {
    let body = encode(parts);
    answer(&exchange(h, head(h, cookie, Some(body.len())), vec![body]).await)
}

/// The status line and the `{reason}` of an answer read off a raw socket.
fn answer(text: &str) -> (u16, String) {
    let status = text
        .split_whitespace()
        .nth(1)
        .unwrap_or("0")
        .parse()
        .unwrap();
    let reason = text
        .split("\"reason\":\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap_or("")
        .to_owned();
    (status, reason)
}

fn staging(h: &Harness) -> PathBuf {
    h.attachments.with_file_name("guest-upload-staging")
}

fn files_under(dir: &Path) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&next) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else {
                found.insert(path.to_string_lossy().into_owned());
            }
        }
    }
    found
}

/// Everything a refused upload could have written: the attachments, the staging and the state
/// directory around them.
fn everything(h: &Harness) -> BTreeSet<String> {
    let root = h.attachments.parent().unwrap();
    files_under(root)
        .into_iter()
        .filter(|path| {
            !path.contains("/logs/") && !path.contains("/db/") && !path.contains(".sqlite")
        })
        .collect()
}

async fn pending(h: &Harness) -> Vec<t3_contracts::guest_share::ThreadGuestMessage> {
    let thread = h
        .runtime
        .projections
        .thread(ThreadId("thread:shared".into()))
        .await
        .unwrap()
        .unwrap();
    thread
        .guest_share
        .flatten()
        .map(|share| share.messages)
        .unwrap_or_default()
}

fn attachments_of(message: &t3_contracts::guest_share::ThreadGuestMessage) -> Vec<ChatAttachment> {
    message.attachments.clone().flatten().unwrap_or_default()
}

/// The owner answers every waiting message, which frees the queue and deletes their files.
async fn dismiss_all(h: &Harness) {
    for message in pending(h).await {
        if message.status != t3_contracts::guest_share::ThreadGuestMessageStatus::Pending {
            continue;
        }
        command(
            &h.runtime,
            json!({"type":"thread.guest-message.dismiss","commandId":format!("d:{}", message.id.0),
                "threadId":"thread:shared","guestMessageId":message.id.0}),
        )
        .await;
    }
}

/// A refused upload changes nothing: no message, no file anywhere, an empty staging area.
async fn nothing_changed(h: &Harness, before: &BTreeSet<String>, what: &str) {
    let waiting = pending(h)
        .await
        .into_iter()
        .filter(|m| m.status == t3_contracts::guest_share::ThreadGuestMessageStatus::Pending)
        .count();
    assert_eq!(waiting, 0, "{what}: a message was queued");
    assert_eq!(&everything(h), before, "{what}: files were left behind");
    assert!(
        files_under(&staging(h)).is_empty(),
        "{what}: staging was not emptied"
    );
}

#[tokio::test]
async fn a_guest_sends_text_and_files_in_one_message() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let before = everything(&h);
    let parts = form(
        &h,
        "  two\r\nlines  ",
        vec![
            file("shot.png", "image/png", PNG),
            file("notes.txt", "text/plain; charset=utf-8", b"hello"),
        ],
    );
    let response = post(&h, &cookie, &parts).await;
    assert_eq!(response.status(), 204);
    assert_eq!(response.headers()["cache-control"], "no-store");

    let messages = pending(&h).await;
    assert_eq!(messages.len(), 1);
    // Form data sends every line break as CRLF; the guest typed LF.
    assert_eq!(messages[0].text, "two\nlines");
    let stored = attachments_of(&messages[0]);
    let [ChatAttachment::Image(image), ChatAttachment::File(note)] = stored.as_slice() else {
        panic!("{stored:?}");
    };
    assert_eq!(
        (
            image.name.as_str(),
            image.mime_type.as_str(),
            image.size_bytes
        ),
        ("shot.png", "image/png", PNG.len() as u64)
    );
    assert_eq!(
        (note.name.as_str(), note.mime_type.as_str(), note.size_bytes),
        ("notes.txt", "text/plain", 5)
    );
    // The owner's attachment directory holds exactly the two files, under server-made names.
    let written = files_under(&h.attachments);
    assert_eq!(written.len(), 2, "{written:?}");
    for path in &written {
        let name = Path::new(path).file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("thread-shared-"), "{name}");
    }
    assert!(
        written
            .iter()
            .any(|path| std::fs::read(path).unwrap() == PNG)
    );
    assert!(
        written
            .iter()
            .any(|path| std::fs::read(path).unwrap() == b"hello")
    );
    #[cfg(unix)]
    for path in &written {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "{path} is readable by others: {mode:o}");
    }
    assert!(files_under(&staging(&h)).is_empty());
    assert_eq!(
        everything(&h).len(),
        before.len() + 2,
        "only the two attachments were written"
    );

    // The guest reads its own waiting files back: the image inline, the file as a download.
    let image_url = format!(
        "{}/api/guest/attachment?share={}&id={}",
        h.base, h.id, image.id
    );
    let read = h
        .http
        .get(&image_url)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(read.status(), 200);
    assert_eq!(read.headers()["content-type"], "image/png");
    assert_eq!(read.bytes().await.unwrap(), PNG);
    h.finish().await;
}

#[tokio::test]
async fn files_alone_and_a_json_message_both_still_send() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let response = post(
        &h,
        &cookie,
        &form(&h, "", vec![file("a.txt", "text/plain", b"x")]),
    )
    .await;
    assert_eq!(response.status(), 204);
    let response = h
        .http
        .post(format!("{}/api/guest/messages?share={}", h.base, h.id))
        .header("cookie", &cookie)
        .json(&json!({"shareId": h.id, "text": "text only"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    let messages = pending(&h).await;
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].text, "");
    assert_eq!(messages[1].text, "text only");
    h.finish().await;
}

/// Every count, size and type limit at its last value that passes and the first that does not.
#[tokio::test]
async fn the_limits_hold_at_their_edges() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let before = everything(&h);
    let one = |name: &str| file(name, "text/plain", b"x");

    // Count: four files go, five do not.
    let five: Vec<_> = (0..5).map(|i| one(&format!("f{i}.txt"))).collect();
    refusal(
        post(&h, &cookie, &form(&h, "t", five)).await,
        400,
        "too_many_files",
        TOO_MANY,
    )
    .await;
    // The parser stops a ninth part before anything else about it matters.
    let nine: Vec<_> = (0..7).map(|i| one(&format!("f{i}.txt"))).collect();
    refusal(
        post(&h, &cookie, &form(&h, "t", nine)).await,
        400,
        "too_many_files",
        TOO_MANY,
    )
    .await;
    nothing_changed(&h, &before, "too many files").await;

    // Size: 10 MiB in total goes, one byte more does not.
    let quarter = TEN_MIB / 4;
    let split = |extra: usize| -> Vec<Part> {
        (0..4)
            .map(|i| {
                let size = quarter + usize::from(i == 3) * extra;
                file(
                    &format!("big{i}.bin"),
                    "application/octet-stream",
                    &vec![7; size],
                )
            })
            .collect()
    };
    refusal(
        post(&h, &cookie, &form(&h, "t", split(1))).await,
        400,
        "too_large",
        TOO_LARGE,
    )
    .await;
    nothing_changed(&h, &before, "one byte over").await;
    let exactly = post(&h, &cookie, &form(&h, "t", split(0))).await;
    assert_eq!(exactly.status(), 204);
    let sent = pending(&h).await;
    assert_eq!(
        attachments_of(&sent[0]).len(),
        4,
        "four files of 10 MiB in total"
    );
    h.finish().await;
}

#[tokio::test]
async fn one_file_of_exactly_ten_mib_goes_and_one_byte_more_does_not() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let before = everything(&h);
    let over = file("a.bin", "application/octet-stream", &vec![1; TEN_MIB + 1]);
    refusal(
        post(&h, &cookie, &form(&h, "t", vec![over])).await,
        400,
        "too_large",
        TOO_LARGE,
    )
    .await;
    nothing_changed(&h, &before, "a file of 10 MiB + 1").await;
    let exact = file("a.bin", "application/octet-stream", &vec![1; TEN_MIB]);
    assert_eq!(
        post(&h, &cookie, &form(&h, "t", vec![exact]))
            .await
            .status(),
        204
    );
    h.finish().await;
}

#[tokio::test]
async fn a_body_past_the_stream_cap_is_refused_declared_or_streamed() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let before = everything(&h);
    // 10 MiB and 64 KiB is the most any message can take, parts and boundaries included.
    let cap = TEN_MIB + 64 * 1024;
    // Declared: refused on the headers, with no body sent at all.
    let text = exchange(&h, head(&h, &cookie, Some(cap + 1)), vec![]).await;
    assert_eq!(answer(&text), (400, "too_large".into()), "{text}");
    // Streamed with no length: refused when the reader passes the cap.
    let mut body = encode(&form(
        &h,
        "t",
        vec![file("a.bin", "application/octet-stream", &[1; 1024])],
    ));
    body.truncate(body.len() - 20);
    let mut pieces = vec![body];
    let mut sent = pieces[0].len();
    while sent <= cap + 1 {
        pieces.push(vec![b'x'; 64 * 1024]);
        sent += 64 * 1024;
    }
    let chunked: Vec<Vec<u8>> = pieces
        .into_iter()
        .map(|piece| {
            let mut framed = format!("{:x}\r\n", piece.len()).into_bytes();
            framed.extend(piece);
            framed.extend_from_slice(b"\r\n");
            framed
        })
        .collect();
    let text = exchange(&h, head(&h, &cookie, None), chunked).await;
    assert_eq!(answer(&text), (400, "too_large".into()), "{text}");
    // The same bytes under the cap but still unfinished do not reach the owner's queue.
    nothing_changed(&h, &before, "a body past the cap").await;
    h.finish().await;
}

/// The body as chunked pieces, so no length is declared and only the reader can refuse it.
fn chunked(body: Vec<u8>) -> Vec<Vec<u8>> {
    body.chunks(64 * 1024)
        .map(|piece| {
            let mut framed = format!("{:x}\r\n", piece.len()).into_bytes();
            framed.extend_from_slice(piece);
            framed.extend_from_slice(b"\r\n");
            framed
        })
        .collect()
}

/// Each limit of the reader stands on its own: a refusal that only the later checks would give is
/// "invalid", not "too large", and by then the body has been read.
#[tokio::test]
async fn the_reader_refuses_a_single_part_and_a_whole_body_past_their_own_caps() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let before = everything(&h);
    // One text part a little over 10 MiB, under the body cap: only the per-part cap refuses it.
    let big = "a".repeat(TEN_MIB + 1000);
    let body = encode(&[field("shareId", &h.id), field("text", &big)]);
    assert!(
        body.len() < TEN_MIB + 64 * 1024,
        "the test needs the body under its own cap"
    );
    let text = exchange(&h, head(&h, &cookie, None), chunked(body)).await;
    assert_eq!(
        answer(&text),
        (400, "too_large".into()),
        "one part past 10 MiB: {text}"
    );
    // Two parts of 6 MiB: each is under the part cap, together they pass the body cap. Read to the
    // end they would be a duplicate field (invalid); the reader stops at the cap first.
    let half = "a".repeat(6 * 1024 * 1024);
    let body = encode(&[
        field("shareId", &h.id),
        field("text", &half),
        field("text", &half),
    ]);
    let text = exchange(&h, head(&h, &cookie, None), chunked(body)).await;
    assert_eq!(
        answer(&text),
        (400, "too_large".into()),
        "two parts past the body cap: {text}"
    );
    nothing_changed(&h, &before, "a part past its cap").await;
    h.finish().await;
}

#[tokio::test]
async fn text_is_trimmed_and_measured_in_utf16_units() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let before = everything(&h);
    let edge = "a".repeat(GUEST_MESSAGE_MAX_LENGTH);
    let padded = format!("  {edge}  ");
    assert_eq!(
        post(&h, &cookie, &form(&h, &padded, vec![])).await.status(),
        204
    );
    let over = "a".repeat(GUEST_MESSAGE_MAX_LENGTH + 1);
    refusal(
        post(&h, &cookie, &form(&h, &over, vec![])).await,
        400,
        "invalid",
        INVALID,
    )
    .await;
    // An emoji is two units: 2000 fit, 2001 do not.
    let emoji = "😀".repeat(GUEST_MESSAGE_MAX_LENGTH / 2);
    assert_eq!(
        post(&h, &cookie, &form(&h, &emoji, vec![])).await.status(),
        204
    );
    let emoji = "😀".repeat(GUEST_MESSAGE_MAX_LENGTH / 2 + 1);
    refusal(
        post(&h, &cookie, &form(&h, &emoji, vec![])).await,
        400,
        "invalid",
        INVALID,
    )
    .await;
    // Nothing to send.
    refusal(
        post(&h, &cookie, &form(&h, " \t\r\n ", vec![])).await,
        400,
        "empty",
        EMPTY,
    )
    .await;
    assert_eq!(pending(&h).await.len(), 2);
    assert_eq!(pending(&h).await[0].text, edge);
    assert_eq!(files_under(&h.attachments), before_attachments(&before, &h));
    h.finish().await;
}

fn before_attachments(before: &BTreeSet<String>, h: &Harness) -> BTreeSet<String> {
    before
        .iter()
        .filter(|path| path.starts_with(h.attachments.to_str().unwrap()))
        .cloned()
        .collect()
}

#[tokio::test]
async fn files_must_be_what_their_type_says() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let before = everything(&h);
    let webp = b"RIFF\0\0\0\0WEBPVP8 ";
    for (what, part) in [
        ("an empty file", file("a.txt", "text/plain", b"")),
        (
            "an SVG",
            file("a.svg", "image/svg+xml", b"<svg onload=alert(1)>"),
        ),
        ("HEIC", file("a.heic", "image/heic", b"ftypheic")),
        (
            "HTML sent as PNG",
            file("a.png", "image/png", b"<html><script>"),
        ),
        ("a PNG sent as JPEG", file("a.jpg", "image/jpeg", PNG)),
        (
            "a truncated PNG signature",
            file("a.png", "image/png", &PNG[..7]),
        ),
    ] {
        refusal(
            post(&h, &cookie, &form(&h, "t", vec![part])).await,
            400,
            "unsupported_file",
            UNSUPPORTED,
        )
        .await;
        nothing_changed(&h, &before, what).await;
    }
    // A later bad file refuses the earlier good ones too, and nothing stays on disk.
    let mixed = vec![
        file("ok.png", "image/png", PNG),
        file("ok.txt", "text/plain", b"x"),
        file("bad.png", "image/png", b"<html>"),
    ];
    refusal(
        post(&h, &cookie, &form(&h, "t", mixed)).await,
        400,
        "unsupported_file",
        UNSUPPORTED,
    )
    .await;
    nothing_changed(&h, &before, "a bad file after good ones").await;
    // The accepted image types, and a type the server does not know, go through.
    for (name, kind, bytes) in [
        ("a.png", "image/png", PNG),
        ("a.jpg", "image/jpeg", b"\xff\xd8\xff\xe0abc".as_slice()),
        ("a.gif", "image/gif", b"GIF89a"),
        ("a.webp", "image/webp", webp),
        ("a.pdf", "application/pdf", b"%PDF-1.7"),
        ("a.mp4", "video/mp4", b"\0\0\0\x18ftypmp42"),
        // Not a media type at all, so the parser makes the part raw bytes: a file, not an image.
        ("a", "image/", b"x"),
    ] {
        dismiss_all(&h).await;
        let response = post(&h, &cookie, &form(&h, "", vec![file(name, kind, bytes)])).await;
        assert_eq!(response.status(), 204, "{name}");
    }
    h.finish().await;
}

#[tokio::test]
async fn hostile_filenames_never_reach_a_path_or_a_header() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let outside = h.attachments.parent().unwrap().to_path_buf();
    let before = everything(&h);
    // The part's header parser takes no control bytes: such a request is not a message.
    let rejected = "The owner's server rejected this request.";
    for raw in [
        &b"a\x00b.txt"[..],
        b"a\x01b.txt",
        b"a\x07b.txt",
        b"a\x7fb.txt",
    ] {
        let parts = form(&h, "t", vec![upload(raw, "text/plain", b"x")]);
        refusal(post(&h, &cookie, &parts).await, 409, "rejected", rejected).await;
    }
    nothing_changed(&h, &before, "control bytes in a file name").await;
    let long = "n".repeat(600);
    let names: Vec<(Vec<u8>, String)> = vec![
        (b"../../escape.txt".to_vec(), ".._.._escape.txt".into()),
        (b"..\\..\\escape.txt".to_vec(), ".._.._escape.txt".into()),
        (b"/etc/passwd".to_vec(), "_etc_passwd".into()),
        (
            b"C:\\Windows\\win.ini".to_vec(),
            "C:_Windows_win.ini".into(),
        ),
        (b"a\tb.txt".to_vec(), "a_b.txt".into()),
        ("a\u{85}b\u{9f}.txt".as_bytes().to_vec(), "a_b_.txt".into()),
        (
            "invoice\u{202e}fdp.exe".as_bytes().to_vec(),
            "invoice_fdp.exe".into(),
        ),
        (b"   ".to_vec(), "file".into()),
        (b"".to_vec(), "file".into()),
        (long.as_bytes().to_vec(), long[..255].to_owned()),
    ];
    for (raw, shown) in names {
        // Three waiting messages is all the owner's queue takes.
        dismiss_all(&h).await;
        let label = String::from_utf8_lossy(&raw).into_owned();
        let response = post(
            &h,
            &cookie,
            &form(&h, "t", vec![upload(&raw, "text/plain", b"x")]),
        )
        .await;
        assert_eq!(response.status(), 204, "{label:?}");
        let messages = pending(&h).await;
        let message = messages
            .iter()
            .find(|m| m.status == t3_contracts::guest_share::ThreadGuestMessageStatus::Pending)
            .unwrap();
        let attached = attachments_of(message);
        let [ChatAttachment::File(stored)] = attached.as_slice() else {
            panic!("{message:?}");
        };
        assert_eq!(stored.name, shown, "{label:?}");
        // Nothing was written anywhere but the attachments directory, in a file of its own.
        for path in everything(&h).difference(&before) {
            assert!(
                path.starts_with(h.attachments.to_str().unwrap()),
                "{path} is outside the attachments directory"
            );
            let relative = Path::new(path).strip_prefix(&h.attachments).unwrap();
            assert_eq!(relative.components().count(), 1, "{relative:?}");
        }
        assert!(!outside.join("escape.txt").exists());
        assert!(!h.attachments.join("escape.txt").exists());
    }
    h.finish().await;
}

/// Hostile bodies a browser never sends. Each one is refused with a status and leaves nothing.
#[tokio::test]
async fn malformed_multipart_bodies_are_refused_and_leave_nothing() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let before = everything(&h);
    let good = encode(&form(&h, "t", vec![file("a.txt", "text/plain", b"x")]));
    let send = |content_type: &str, body: Vec<u8>| {
        let (http, base, id) = (h.http.clone(), h.base.clone(), h.id.clone());
        let (cookie, content_type) = (cookie.clone(), content_type.to_owned());
        async move {
            http.post(format!("{base}/api/guest/messages?share={id}"))
                .header("cookie", cookie)
                .header("content-type", content_type)
                .body(body)
                .send()
                .await
                .unwrap()
        }
    };
    let rejected = "The owner's server rejected this request.";
    // No boundary, a different boundary, no body, a body with no parts, no closing boundary.
    refusal(
        send("multipart/form-data", good.clone()).await,
        409,
        "rejected",
        rejected,
    )
    .await;
    refusal(
        send("multipart/form-data; boundary=other", good.clone()).await,
        409,
        "rejected",
        rejected,
    )
    .await;
    refusal(
        send(&multipart_type(), Vec::new()).await,
        409,
        "rejected",
        rejected,
    )
    .await;
    refusal(
        send(
            &multipart_type(),
            format!("--{BOUNDARY}--\r\n").into_bytes(),
        )
        .await,
        400,
        "invalid",
        INVALID,
    )
    .await;
    // Truncated: inside the first part, inside the file, and before the closing boundary.
    for cut in [30, good.len() / 2, good.len() - 4] {
        refusal(
            send(&multipart_type(), good[..cut].to_vec()).await,
            409,
            "rejected",
            rejected,
        )
        .await;
    }
    // A part with no name.
    let nameless = Part {
        headers: vec![b"Content-Disposition: form-data".to_vec()],
        body: b"x".to_vec(),
    };
    refusal(
        send(&multipart_type(), encode(&[nameless])).await,
        409,
        "rejected",
        rejected,
    )
    .await;
    // Duplicate fields are a hostile form, not a message.
    for duplicated in [
        vec![
            field("shareId", &h.id),
            field("text", "a"),
            field("text", "b"),
        ],
        vec![
            field("shareId", &h.id),
            field("shareId", &h.id),
            field("text", "a"),
        ],
    ] {
        refusal(
            post(&h, &cookie, &duplicated).await,
            400,
            "invalid",
            INVALID,
        )
        .await;
    }
    // A missing or foreign share id.
    refusal(
        post(&h, &cookie, &[field("text", "a")]).await,
        400,
        "invalid",
        INVALID,
    )
    .await;
    refusal(
        post(
            &h,
            &cookie,
            &[field("shareId", "someone-else"), field("text", "a")],
        )
        .await,
        400,
        "invalid",
        INVALID,
    )
    .await;
    // A text that is not text.
    let binary = Part {
        headers: vec![b"Content-Disposition: form-data; name=\"text\"".to_vec()],
        body: vec![0xff, 0xfe, 0x00],
    };
    // (Decoded lossily, as the browser's own decoder would: a message of replacement marks.)
    let response = post(&h, &cookie, &[field("shareId", &h.id), binary]).await;
    assert_eq!(response.status(), 204);
    dismiss_all(&h).await;
    let after = everything(&h);
    assert_eq!(after, before, "no file for any refused body");
    assert!(files_under(&staging(&h)).is_empty());
    // A body that is not multipart at all is a JSON message that does not parse.
    refusal(
        send("text/plain", good.clone()).await,
        400,
        "invalid",
        INVALID,
    )
    .await;
    refusal(
        send("application/json", b"{".to_vec()).await,
        400,
        "invalid",
        INVALID,
    )
    .await;
    h.finish().await;
}

#[tokio::test]
async fn huge_headers_and_part_floods_are_refused() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let before = everything(&h);
    // A header block past 16 KiB is refused; one under it is not.
    let mut fat = file("a.txt", "text/plain", b"x");
    fat.headers
        .push(format!("X-Pad: {}", "p".repeat(1 << 20)).into_bytes());
    let body = encode(&form(&h, "t", vec![fat]));
    let text = exchange(&h, head(&h, &cookie, Some(body.len())), vec![body]).await;
    assert_eq!(answer(&text), (409, "rejected".into()), "{text}");
    let mut edge = file("a.txt", "text/plain", b"x");
    edge.headers
        .push(format!("X-Pad: {}", "p".repeat(20 * 1024)).into_bytes());
    assert_eq!(
        post_raw(&h, &cookie, &form(&h, "t", vec![edge])).await,
        (409, "rejected".into())
    );
    // More headers than a part may carry.
    let mut many = file("a.txt", "text/plain", b"x");
    for index in 0..150 {
        many.headers.push(format!("X-{index}: y").into_bytes());
    }
    assert_eq!(
        post_raw(&h, &cookie, &form(&h, "t", vec![many])).await,
        (409, "rejected".into())
    );
    // Hundreds of tiny parts end at the ninth.
    let flood: Vec<_> = (0..500).map(|i| field(&format!("f{i}"), "x")).collect();
    assert_eq!(
        post_raw(&h, &cookie, &flood).await,
        (400, "too_many_files".into())
    );
    // A multi-megabyte field that is not a file.
    let big = "z".repeat(TEN_MIB + 64 * 1024);
    let parts = [field("shareId", &h.id), field("text", &big)];
    assert_eq!(
        post_raw(&h, &cookie, &parts).await,
        (400, "too_large".into())
    );
    nothing_changed(&h, &before, "headers and floods").await;
    // A header block under the cap is an ordinary part.
    let mut fits = file("a.txt", "text/plain", b"x");
    fits.headers
        .push(format!("X-Pad: {}", "p".repeat(8 * 1024)).into_bytes());
    assert_eq!(
        post(&h, &cookie, &form(&h, "t", vec![fits])).await.status(),
        204
    );
    h.finish().await;
}

#[tokio::test]
async fn parts_that_are_not_the_message_are_read_and_ignored() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let before = everything(&h);
    // A file under another name is not attached, and never stored.
    let stray = Part {
        headers: vec![
            b"Content-Disposition: form-data; name=\"other\"; filename=\"x.txt\"".to_vec(),
            b"Content-Type: text/plain".to_vec(),
        ],
        body: b"stray".to_vec(),
    };
    let parts = form(&h, "t", vec![stray, field("extra", "ignored")]);
    assert_eq!(post(&h, &cookie, &parts).await.status(), 204);
    let sent = pending(&h).await;
    assert!(attachments_of(&sent[0]).is_empty());
    assert_eq!(everything(&h), before);
    h.finish().await;
}

#[tokio::test]
async fn the_session_is_checked_before_a_byte_of_the_body_is_read() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let before = everything(&h);
    let url = format!("/api/guest/messages?share={}", h.id);
    let addr = h.base.trim_start_matches("http://").to_owned();
    // The body is promised at 10 MiB and never sent: an answer can only come from a refusal made
    // on the headers alone.
    for (what, cookie_header, status, reason) in [
        ("no cookie", String::new(), 403, "invalid"),
        (
            "another share's cookie",
            "t3_guest_other=abc".to_owned(),
            403,
            "invalid",
        ),
        (
            "a forged token",
            format!("t3_guest_{}=forged.token", h.id),
            403,
            "invalid",
        ),
    ] {
        let mut socket = tokio::net::TcpStream::connect(&addr).await.unwrap();
        let head = format!(
            "POST {url} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: {}\r\nContent-Length: {}\r\n{}\r\n",
            multipart_type(),
            TEN_MIB,
            if cookie_header.is_empty() {
                String::new()
            } else {
                format!("Cookie: {cookie_header}\r\n")
            },
        );
        socket.write_all(head.as_bytes()).await.unwrap();
        socket.write_all(b"--").await.unwrap();
        let mut answer = vec![0u8; 4096];
        let read = tokio::time::timeout(Duration::from_secs(30), socket.read(&mut answer))
            .await
            .unwrap_or_else(|_| panic!("{what}: no reply within 30 s while the body was withheld"))
            .unwrap();
        let text = String::from_utf8_lossy(&answer[..read]).into_owned();
        assert!(
            text.starts_with(&format!("HTTP/1.1 {status}")),
            "{what}: {text}"
        );
        assert!(
            text.contains(&format!("\"reason\":\"{reason}\"")),
            "{what}: {text}"
        );
    }
    // The real cookie is not refused on the headers: it is read, and it times out the test's
    // patience instead of being answered.
    let mut socket = tokio::net::TcpStream::connect(&addr).await.unwrap();
    let head = format!(
        "POST {url} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: {}\r\nContent-Length: {TEN_MIB}\r\nCookie: {cookie}\r\n\r\n--",
        multipart_type()
    );
    socket.write_all(head.as_bytes()).await.unwrap();
    let mut answer = vec![0u8; 64];
    assert!(
        tokio::time::timeout(Duration::from_millis(600), socket.read(&mut answer))
            .await
            .is_err(),
        "a valid session waits for its body"
    );
    drop(socket);
    // The abandoned upload leaves nothing.
    for _ in 0..50 {
        if files_under(&staging(&h)).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    nothing_changed(&h, &before, "a dropped connection").await;
    h.finish().await;
}

#[tokio::test]
async fn a_cookie_for_another_share_or_a_replaced_share_cannot_upload() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let before = everything(&h);
    let (other_id, other_cookie) = other_share_of(&h).await;
    // This share's name with the other share's cookie, and the other share's page.
    let swapped = other_cookie.replace(
        &format!("t3_guest_{other_id}"),
        &format!("t3_guest_{}", h.id),
    );
    refusal(
        post(
            &h,
            &swapped,
            &form(&h, "t", vec![file("a.txt", "text/plain", b"x")]),
        )
        .await,
        403,
        "invalid",
        "This guest link is not valid.",
    )
    .await;
    // A page of an older link: the cookie is right, the form names another share.
    let stale = vec![field("shareId", &other_id), field("text", "t")];
    refusal(post(&h, &cookie, &stale).await, 400, "invalid", INVALID).await;
    nothing_changed(&h, &before, "another share's cookie").await;
    h.finish().await;
}

/// A second share of the same server (on the private thread) and its joined guest's cookie.
async fn other_share_of(h: &Harness) -> (String, String) {
    let created = h
        .guest
        .sharing
        .create(t3_contracts::guest_share::GuestShareCreateInput {
            thread_id: ThreadId("thread:private".into()),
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

#[tokio::test]
async fn a_closed_share_a_new_link_and_an_expired_guest_cannot_upload() {
    let now = chrono::Utc::now().timestamp_millis();
    let clock = Arc::new(ManualClock(std::sync::atomic::AtomicI64::new(now)));
    let h = harness(clock.clone()).await;
    let cookie = redeem(&h).await;
    let before = everything(&h);
    let parts = form(&h, "t", vec![file("a.txt", "text/plain", b"x")]);
    assert_eq!(post(&h, &cookie, &parts).await.status(), 204);
    dismiss_all(&h).await;
    // The dismissed message's file is deleted once the command has committed.
    let after_first = everything_settles_to(&h, &before, "a dismissed message's file").await;
    let inactive = "This guest link is no longer active.";

    // Closed by the owner: refused at once, nothing written.
    command(
        &h.runtime,
        json!({"type":"thread.guest-share.close","commandId":"test:close","threadId":"thread:shared"}),
    )
    .await;
    refusal(post(&h, &cookie, &parts).await, 403, "inactive", inactive).await;
    assert_eq!(everything(&h), after_first, "a closed share wrote a file");
    assert!(files_under(&staging(&h)).is_empty());

    // A new link on the thread: the old page's cookie names the old share.
    let created = h
        .guest
        .sharing
        .create(t3_contracts::guest_share::GuestShareCreateInput {
            thread_id: ThreadId("thread:shared".into()),
        })
        .await
        .unwrap()
        .into_inner();
    refusal(post(&h, &cookie, &parts).await, 403, "inactive", inactive).await;
    assert_eq!(everything(&h), after_first, "a replaced share wrote a file");

    // The new link, redeemed, then past its lifetime.
    let redeemed = h
        .http
        .post(format!("{}/api/guest/redeem", h.base))
        .json(&json!({"credential": created.url.0.split_once('#').unwrap().1, "name": "Next"}))
        .send()
        .await
        .unwrap();
    assert_eq!(redeemed.status(), 204);
    let next_cookie = redeemed.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let next_parts = vec![
        field("shareId", &created.share.id.0),
        field("text", "t"),
        file("a.txt", "text/plain", b"x"),
    ];
    clock.0.fetch_add(
        t3_contracts::guest_share::GUEST_SHARE_TTL_MS as i64 + 1,
        std::sync::atomic::Ordering::SeqCst,
    );
    let response = post_as(&h, &next_cookie, &created.share.id.0, encode(&next_parts)).await;
    refusal(response, 403, "inactive", inactive).await;
    assert_eq!(everything(&h), after_first, "an expired guest wrote a file");
    assert!(files_under(&staging(&h)).is_empty());
    let _ = before;
    h.finish().await;
}

/// The share closes while the body is still arriving: the owner's server refuses the finished
/// message and drops everything it staged.
#[tokio::test]
async fn a_share_revoked_mid_upload_stores_nothing() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let before = everything(&h);
    let body = encode(&form(
        &h,
        "t",
        vec![file("a.bin", "application/octet-stream", &[3; 4096])],
    ));
    let addr = h.base.trim_start_matches("http://").to_owned();
    let head = format!(
        "POST /api/guest/messages?share={} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: {}\r\nContent-Length: {}\r\nCookie: {cookie}\r\n\r\n",
        h.id,
        multipart_type(),
        body.len()
    );
    let mut socket = tokio::net::TcpStream::connect(&addr).await.unwrap();
    socket.write_all(head.as_bytes()).await.unwrap();
    // Everything but the closing boundary, so the file is staged and the message is not yet whole.
    let cut = body.len() - 8;
    socket.write_all(&body[..cut]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    command(
        &h.runtime,
        json!({"type":"thread.guest-share.close","commandId":"test:mid-upload","threadId":"thread:shared"}),
    )
    .await;
    socket.write_all(&body[cut..]).await.unwrap();
    let mut answer = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), socket.read_to_end(&mut answer))
        .await
        .unwrap()
        .unwrap();
    let text = String::from_utf8_lossy(&answer).into_owned();
    assert!(text.starts_with("HTTP/1.1 403"), "{text}");
    assert!(pending(&h).await.is_empty());
    assert_eq!(everything(&h), before);
    assert!(files_under(&staging(&h)).is_empty());
    h.finish().await;
}

/// The owner's queue takes three waiting messages and 20 MiB of waiting files. Concurrent
/// uploads race for what is left, and the losers leave nothing behind.
#[tokio::test]
async fn concurrent_uploads_cannot_pass_the_waiting_file_quota() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let before = everything(&h);
    let eight_mib = 8 * 1024 * 1024;
    let mut sends = Vec::new();
    for index in 0..6 {
        let part = file(
            &format!("big{index}.bin"),
            "application/octet-stream",
            &vec![index as u8; eight_mib],
        );
        let body = encode(&form(&h, &format!("m{index}"), vec![part]));
        let (http, base, id, cookie) =
            (h.http.clone(), h.base.clone(), h.id.clone(), cookie.clone());
        sends.push(tokio::spawn(async move {
            http.post(format!("{base}/api/guest/messages?share={id}"))
                .header("cookie", cookie)
                .header("content-type", multipart_type())
                .body(body)
                .send()
                .await
                .unwrap()
        }));
    }
    let mut accepted = 0;
    for send in sends {
        let response = send.await.unwrap();
        match response.status().as_u16() {
            204 => accepted += 1,
            409 => {
                let body = response.json::<Value>().await.unwrap();
                assert_eq!(body["reason"], "files_busy", "{body}");
                assert_eq!(
                    body["message"],
                    "Wait for the owner to answer your earlier messages before you attach more files."
                );
            }
            other => panic!("{other}"),
        }
    }
    // 20 MiB of waiting files: two messages of 8 MiB fit, a third would make 24.
    assert_eq!(accepted, 2);
    let waiting = pending(&h).await;
    assert_eq!(waiting.len(), 2);
    let bytes: u64 = waiting
        .iter()
        .flat_map(attachments_of)
        .map(|attachment| match attachment {
            ChatAttachment::File(file) => file.size_bytes,
            other => panic!("{other:?}"),
        })
        .sum();
    assert_eq!(bytes, 2 * eight_mib as u64);
    // Exactly the files of the accepted messages are on disk, and the staging area is empty.
    let written = files_under(&h.attachments);
    assert_eq!(written.len(), 2, "{written:?}");
    assert_eq!(everything(&h).len(), before.len() + 2);
    assert!(files_under(&staging(&h)).is_empty());
    h.finish().await;
}

#[tokio::test]
async fn the_owner_queue_of_three_refuses_a_fourth_message_and_keeps_no_file() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    for index in 0..3 {
        let parts = form(
            &h,
            &format!("m{index}"),
            vec![file("a.txt", "text/plain", b"x")],
        );
        assert_eq!(post(&h, &cookie, &parts).await.status(), 204);
    }
    let before = everything(&h);
    let parts = form(&h, "fourth", vec![file("a.txt", "text/plain", b"x")]);
    refusal(
        post(&h, &cookie, &parts).await,
        409,
        "busy",
        "Wait for the owner to answer your earlier messages.",
    )
    .await;
    assert_eq!(everything(&h), before);
    assert_eq!(pending(&h).await.len(), 3);
    h.finish().await;
}

/// A part with the headers a test chooses, for what a browser would never write.
fn part(disposition: &str, content_type: Option<&str>, body: &[u8]) -> Part {
    let mut headers = vec![format!("Content-Disposition: {disposition}").into_bytes()];
    headers.extend(content_type.map(|kind| format!("Content-Type: {kind}").into_bytes()));
    Part {
        headers,
        body: body.to_vec(),
    }
}

/// What is stored for the one message a post made: each attachment's name and type.
async fn stored_names(h: &Harness) -> Vec<(String, String)> {
    let waiting = pending(h).await;
    let message = waiting.last().expect("a message");
    attachments_of(message)
        .iter()
        .map(|attachment| match attachment {
            ChatAttachment::Image(image) => (image.name.clone(), image.mime_type.clone()),
            ChatAttachment::File(file) => (file.name.clone(), file.mime_type.clone()),
            other => panic!("{other:?}"),
        })
        .collect()
}

/// The TypeScript server's parser takes a quoted pair as written, so a name that ends in a
/// backslash never closes its quote and the whole part is refused. It is not dropped quietly.
#[tokio::test]
async fn a_file_name_ending_in_a_backslash_is_refused_not_dropped() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let before = everything(&h);
    for name in [&b"trail\\"[..], b"C:\\logs\\\\\\", b"\\"] {
        let parts = form(
            &h,
            "see attached",
            vec![upload(name, "text/plain", b"important data")],
        );
        refusal(
            post(&h, &cookie, &parts).await,
            409,
            "rejected",
            "The owner's server rejected this request.",
        )
        .await;
        nothing_changed(&h, &before, "a name ending in a backslash").await;
    }
    // An even run of them closes the quote: the name is only a name, and not one that is kept.
    let parts = form(&h, "t", vec![upload(b"C:\\logs\\\\", "text/plain", b"x")]);
    assert_eq!(post(&h, &cookie, &parts).await.status(), 204);
    assert_eq!(
        stored_names(&h).await,
        [("C:_logs__".to_owned(), "text/plain".to_owned())]
    );
    dismiss_all(&h).await;
    // A backslash inside the name is fine too.
    let parts = form(
        &h,
        "t",
        vec![upload(b"a\\\\b\\\"c.txt", "text/plain", b"x")],
    );
    assert_eq!(post(&h, &cookie, &parts).await.status(), 204);
    assert_eq!(
        stored_names(&h).await,
        [("a__b_\"c.txt".to_owned(), "text/plain".to_owned())]
    );
    h.finish().await;
}

/// `filename*` (RFC 8187) is how a client sends a name it cannot write plainly; it wins over
/// `filename`, and one that does not decode is refused.
#[tokio::test]
async fn an_extended_file_name_is_decoded_as_the_typescript_server_decodes_it() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let cases = [
        (
            r#"form-data; name="file"; filename*=UTF-8''r%C3%A9sum%C3%A9.txt"#,
            "résumé.txt",
        ),
        (
            r#"form-data; name="file"; filename="plain.txt"; filename*=utf-8'en'star%20name.txt"#,
            "star name.txt",
        ),
        (
            r#"form-data; name="file"; filename*=ISO-8859-1''caf%E9.txt"#,
            "café.txt",
        ),
        (
            r#"form-data; name="file"; filename*=UTF-8''..%2F..%2Fetc%2Fpasswd"#,
            ".._.._etc_passwd",
        ),
    ];
    for (disposition, expected) in cases {
        let parts = form(&h, "t", vec![part(disposition, Some("text/plain"), b"x")]);
        assert_eq!(
            post(&h, &cookie, &parts).await.status(),
            204,
            "{disposition}"
        );
        assert_eq!(
            stored_names(&h).await,
            [(expected.to_owned(), "text/plain".to_owned())],
            "{disposition}"
        );
        dismiss_all(&h).await;
    }
    for disposition in [
        r#"form-data; name="file"; filename*=UTF-8''%FF.txt"#,
        r#"form-data; name="file"; filename*=KOI8-R''x.txt"#,
        r#"form-data; name="file"; filename="a.txt"; filename="b.txt""#,
    ] {
        let parts = form(&h, "t", vec![part(disposition, Some("text/plain"), b"x")]);
        refusal(
            post(&h, &cookie, &parts).await,
            409,
            "rejected",
            "The owner's server rejected this request.",
        )
        .await;
    }
    dismiss_all(&h).await;
    h.finish().await;
}

/// A part the guest page names `file` is a file whatever its headers say, so a client whose file
/// name cannot be read still has its file stored (under the fallback name) and not discarded
/// beside a message that went through.
#[tokio::test]
async fn a_part_named_file_is_stored_even_without_a_file_name() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    for (headers, expected) in [
        (
            part(r#"form-data; name="file""#, Some("text/plain"), b"words"),
            ("file", "text/plain"),
        ),
        (
            part(r#"form-data; name="file""#, None, b"words"),
            ("file", "text/plain"),
        ),
        (
            part(
                r#"form-data; name="file"; filename="""#,
                Some("text/plain"),
                b"words",
            ),
            ("file", "text/plain"),
        ),
    ] {
        let parts = form(&h, "see attached", vec![headers]);
        assert_eq!(post(&h, &cookie, &parts).await.status(), 204);
        assert_eq!(
            stored_names(&h).await,
            [(expected.0.to_owned(), expected.1.to_owned())]
        );
        dismiss_all(&h).await;
    }
    // A part of another name is still not a file.
    let parts = form(
        &h,
        "t",
        vec![part(r#"form-data; name="other""#, Some("text/plain"), b"x")],
    );
    assert_eq!(post(&h, &cookie, &parts).await.status(), 204);
    assert!(stored_names(&h).await.is_empty());
    h.finish().await;
}

/// A part that repeats `Content-Disposition` is read by its last header (the parser keeps one value
/// per name); the first is never consulted, so nothing a guest puts there is stored or checked.
#[tokio::test]
async fn a_part_with_two_dispositions_is_read_by_its_last_and_only_that_is_stored() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let mut twice = part(
        r#"form-data; name="file"; filename="first.txt""#,
        Some("text/plain"),
        b"words",
    );
    twice
        .headers
        .push(br#"Content-Disposition: form-data; name="file"; filename="second.txt""#.to_vec());
    let parts = form(&h, "see attached", vec![twice]);
    assert_eq!(post(&h, &cookie, &parts).await.status(), 204);
    assert_eq!(
        stored_names(&h).await,
        [("second.txt".to_owned(), "text/plain".to_owned())]
    );
    h.finish().await;
}

/// The type of a part is the TypeScript parser's reading of its header: blanks before `;` are
/// fine, a parameter it cannot read makes the whole type raw bytes. The classifier then sees what
/// it sees there, so an image type with a bad signature is refused whatever the spacing.
#[tokio::test]
async fn a_parts_type_is_read_as_the_typescript_server_reads_it() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let svg = b"<svg xmlns='http://www.w3.org/2000/svg'><script>alert(1)</script></svg>";
    for kind in [
        "image/svg+xml ; charset=utf-8",
        "image/svg+xml;charset=utf-8",
        "IMAGE/PNG ; x=y",
    ] {
        let parts = form(&h, "t", vec![file("bypass", kind, svg)]);
        refusal(
            post(&h, &cookie, &parts).await,
            400,
            "unsupported_file",
            "This file cannot be attached. Images must be PNG, JPEG, GIF, or WebP.",
        )
        .await;
    }
    for (kind, expected) in [
        ("image/png ; charset=utf-8", ("valid.png", "image/png")),
        ("image/png; charset=\"utf-8\"", ("valid.png", "image/png")),
        // A parameter it cannot read: the part is raw bytes, a file, not an image.
        (
            "image/png; badparam",
            ("valid.png", "application/octet-stream"),
        ),
        ("text/plain ; charset=utf-8", ("valid.png", "text/plain")),
    ] {
        let parts = form(&h, "t", vec![file("valid.png", kind, PNG)]);
        assert_eq!(post(&h, &cookie, &parts).await.status(), 204, "{kind}");
        assert_eq!(
            stored_names(&h).await,
            [(expected.0.to_owned(), expected.1.to_owned())],
            "{kind}"
        );
        dismiss_all(&h).await;
    }
    h.finish().await;
}

/// Everything the server keeps settles to `expected`: the cleanup runs after the command commits.
async fn everything_settles_to(
    h: &Harness,
    expected: &BTreeSet<String>,
    what: &str,
) -> BTreeSet<String> {
    for _ in 0..100 {
        if &everything(h) == expected {
            return expected.clone();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(&everything(h), expected, "{what}");
    unreachable!()
}

/// What is on disk settles to `expected`: the cleanup runs after the command commits.
async fn settles_to(h: &Harness, expected: &BTreeSet<String>, what: &str) {
    for _ in 0..100 {
        if &files_under(&h.attachments) == expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(&files_under(&h.attachments), expected, "{what}");
}

/// A file only waits for the owner's answer: dismissing the message, closing the share or opening
/// a new one deletes it, so the cap on waiting files cannot be got round by being dismissed.
#[tokio::test]
async fn files_of_a_dismissed_or_closed_message_are_deleted_and_no_others() {
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let none = files_under(&h.attachments);
    let send = |name: &'static str| {
        let (h, cookie) = (&h, &cookie);
        async move {
            let parts = form(
                h,
                name,
                vec![file(&format!("{name}.txt"), "text/plain", name.as_bytes())],
            );
            assert_eq!(post(h, cookie, &parts).await.status(), 204);
        }
    };
    send("first").await;
    send("second").await;
    let both = files_under(&h.attachments);
    assert_eq!(both.len(), 2);
    // One message is dismissed: its file goes and the other stays.
    let waiting = pending(&h).await;
    let first = waiting.iter().find(|m| m.text == "first").unwrap();
    command(
        &h.runtime,
        json!({"type":"thread.guest-message.dismiss","commandId":"d:first",
            "threadId":"thread:shared","guestMessageId":first.id.0}),
    )
    .await;
    let kept: BTreeSet<_> = {
        let second = attachments_of(waiting.iter().find(|m| m.text == "second").unwrap());
        let [ChatAttachment::File(second)] = second.as_slice() else {
            panic!()
        };
        both.iter()
            .filter(|path| path.contains(&second.id))
            .cloned()
            .collect()
    };
    assert_eq!(kept.len(), 1);
    settles_to(&h, &kept, "a dismissed message's file").await;
    // The share is closed: the file of the message still waiting goes with it.
    command(
        &h.runtime,
        json!({"type":"thread.guest-share.close","commandId":"c:share","threadId":"thread:shared"}),
    )
    .await;
    settles_to(&h, &none, "a closed share's waiting files").await;
    h.finish().await;
}

/// Nothing a guest sends reaches a log line: not the files, the names, the text or the cookie.
#[tokio::test]
async fn no_log_line_carries_what_a_guest_sent() {
    #[derive(Clone, Default)]
    struct Logged(Arc<std::sync::Mutex<Vec<String>>>);
    struct Fields(String);
    impl tracing::field::Visit for Fields {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.push_str(&format!(" {}={value:?}", field.name()));
        }
    }
    impl tracing::Subscriber for Logged {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let mut fields = Fields(event.metadata().target().to_owned());
            event.record(&mut fields);
            self.0.lock().unwrap().push(fields.0);
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }
    let logged = Logged::default();
    let _capture = tracing::subscriber::set_default(logged.clone());
    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let cookie = redeem(&h).await;
    let token = cookie.split_once('=').unwrap().1.to_owned();
    let marker = "zq9secret-marker";
    let parts = form(
        &h,
        &format!("text {marker}"),
        vec![
            upload(
                format!("name-{marker}.txt").as_bytes(),
                "text/plain",
                marker.as_bytes(),
            ),
            file("bad.png", "image/png", marker.as_bytes()),
        ],
    );
    assert_eq!(post(&h, &cookie, &parts).await.status(), 400);
    let parts = form(
        &h,
        &format!("text {marker}"),
        vec![upload(
            format!("name-{marker}.txt").as_bytes(),
            "text/plain",
            marker.as_bytes(),
        )],
    );
    assert_eq!(post(&h, &cookie, &parts).await.status(), 204);
    assert_eq!(
        post_as(
            &h,
            &format!("t3_guest_{}=bad-{marker}", h.id),
            &h.id,
            encode(&parts)
        )
        .await
        .status(),
        403
    );
    // A page frame's grant rides in an address: it is minted, used, refused when wrong, and never
    // written down.
    let published = super::render::page(
        &h,
        super::render::SEGMENT,
        super::render::UUID,
        super::render::PAGE,
    );
    super::media::commit(
        &h,
        vec![super::render::html_item(
            super::media::SHARED,
            "item-page",
            &published,
        )],
    )
    .await;
    let grant = super::render::minted(&h, &cookie, "item-page").await;
    assert_eq!(
        super::render::frame(&h, &h.id, "item-page", &grant)
            .await
            .status(),
        200
    );
    let wrong = format!("{grant}x");
    assert_eq!(
        super::render::frame(&h, &h.id, "item-page", &wrong)
            .await
            .status(),
        403
    );
    let lines = logged.0.lock().unwrap().clone();
    for line in &lines {
        assert!(!line.contains(marker), "{line}");
        assert!(!line.contains(&token), "{line}");
        assert!(!line.contains(&grant), "{line}");
        assert!(!line.contains(&wrong), "{line}");
        assert!(!line.contains("grant="), "{line}");
    }
    h.finish().await;
}

/// The guest page's own client, native host and all, against the real routes: files go up as form
/// data, the owner's queue holds them, and the server's refusals reach the guest in its words.
#[tokio::test]
async fn the_guest_client_uploads_files_over_the_real_routes() {
    use std::rc::Rc;
    use t3_client::guest::{
        http::HttpGuestTransport,
        session::{GuestClient, GuestCredential, GuestPhase, GuestSession, SubmitRefusal},
        transport::{GuestFailure, GuestFile},
    };
    use t3_platform::guest::NativeGuestHttp;

    let h = harness(Arc::new(t3_cloud::SystemClock)).await;
    let origin: url::Url = h.base.parse().unwrap();
    let wake = Rc::new(tokio::sync::Notify::new());
    let notify = {
        let wake = wake.clone();
        move |_: &GuestSession| wake.notify_one()
    };
    let attachment = |name: &str, content_type: &str, bytes: Vec<u8>| GuestFile {
        name: name.into(),
        content_type: content_type.into(),
        bytes,
    };
    tokio::task::LocalSet::new()
        .run_until(async {
            let transport = Rc::new(HttpGuestTransport::new(
                NativeGuestHttp::new(reqwest::Client::builder(), origin).unwrap(),
            ));
            let client = GuestClient::new(
                transport,
                &h.id,
                Some(GuestCredential::new(h.credential.clone())),
                notify,
            );
            client.start().await;
            client.join("Guest").await;
            let running = tokio::task::spawn_local({
                let client = client.clone();
                async move { client.run().await }
            });
            let until = |ready: fn(&GuestSession) -> bool| {
                let (client, wake) = (client.clone(), wake.clone());
                async move {
                    tokio::time::timeout(Duration::from_secs(10), async {
                        while !client.snapshot(ready) {
                            wake.notified().await;
                        }
                    })
                    .await
                    .unwrap();
                }
            };
            until(|s| s.phase == GuestPhase::Live).await;

            // Words and two files, with a name that is not safe to keep.
            client
                .submit_with_files(
                    "two\nlines",
                    vec![
                        attachment("shot.png", "image/png", PNG.to_vec()),
                        attachment("a\"b/../c.txt", "text/plain", b"hello".to_vec()),
                        // Ends in a backslash: the page sends `_`, and the file is stored, not
                        // dropped beside the message.
                        attachment("C:\\logs\\", "text/plain", b"log".to_vec()),
                    ],
                )
                .await
                .unwrap();
            until(|s| s.pending_count() == 1).await;
            let waiting = pending(&h).await;
            assert_eq!(waiting[0].text, "two\nlines");
            let stored = attachments_of(&waiting[0]);
            let [
                ChatAttachment::Image(image),
                ChatAttachment::File(note),
                ChatAttachment::File(log),
            ] = stored.as_slice()
            else {
                panic!("{stored:?}");
            };
            assert_eq!(image.name, "shot.png");
            assert_eq!(note.name, "a%22b_.._c.txt");
            assert_eq!(log.name, "C:_logs_");
            assert_eq!(files_under(&h.attachments).len(), 3);

            // The server's own limits come back in its words, and the guest page stays open.
            let big = |size| attachment("big.bin", "application/octet-stream", vec![9; size]);
            client.submit_with_files("", vec![big(TEN_MIB)]).await.unwrap();
            until(|s| s.pending_count() == 2).await;
            // 20 MiB of waiting files is the most the owner's queue holds.
            let refusal = client.submit_with_files("", vec![big(TEN_MIB)]).await;
            assert_eq!(
                refusal,
                Err(SubmitRefusal::Server(
                    GuestFailure::FilesBusy,
                    "Wait for the owner to answer your earlier messages before you attach more files."
                        .into()
                ))
            );
            assert!(client.snapshot(|s| s.phase == GuestPhase::Live));
            // What the page can tell is refused before it is sent.
            assert_eq!(
                client.submit_with_files("t", vec![attachment("a.svg", "image/svg+xml", vec![1])]).await,
                Err(SubmitRefusal::Files(
                    "This file cannot be attached. Images must be PNG, JPEG, GIF, or WebP.".into()
                ))
            );
            assert_eq!(files_under(&h.attachments).len(), 4, "a refused file was stored");

            // The owner closes the share: the next upload ends the page and stores nothing.
            command(
                &h.runtime,
                json!({"type":"thread.guest-share.close","commandId":"test:e2e-upload-close","threadId":"thread:shared"}),
            )
            .await;
            let _ = tokio::time::timeout(Duration::from_secs(10), running).await;
            // Closing the share deletes the files of the messages still waiting on it.
            settles_to(&h, &BTreeSet::new(), "a closed share's files").await;
        })
        .await;
    assert!(files_under(&staging(&h)).is_empty());
    h.finish().await;
}
