//! The guest HTTP shape shared by every host: request building, SSE decoding, rejection mapping
//! and the transport over a scripted backend.
#![allow(clippy::unwrap_used)]

use futures::{executor::block_on, future::LocalBoxFuture};
use serde_json::{Value, json};
use std::{cell::RefCell, collections::VecDeque, rc::Rc};
use t3_client::guest::{
    http::{
        GuestChunks, GuestHttp, GuestMethod, GuestRequest, GuestResponse, GuestStreamResponse,
        HttpGuestTransport, SseDecoder, rejection, requests,
    },
    transport::{GuestError, GuestFailure, GuestFile, GuestFuture, GuestTransport},
};

#[test]
fn requests_use_the_guest_routes_and_keep_the_invite_out_of_every_url() {
    let redeem = requests::redeem("share_1.secret", "Alex");
    assert_eq!(redeem.method, GuestMethod::Post);
    assert_eq!(redeem.path, "/api/guest/redeem");
    let body: Value = serde_json::from_str(redeem.json.as_deref().unwrap()).unwrap();
    assert_eq!(
        body,
        json!({"credential": "share_1.secret", "name": "Alex"})
    );

    let session = requests::session("a b&c");
    assert_eq!(session.method, GuestMethod::Get);
    assert_eq!(session.path, "/api/guest/session?share=a+b%26c");
    assert_eq!(session.json, None);
    assert_eq!(requests::stream("s1").path, "/api/guest/stream?share=s1");
    let submit = requests::submit("s1", "hi \"there\"");
    assert_eq!(submit.path, "/api/guest/messages?share=s1");
    let body: Value = serde_json::from_str(submit.json.as_deref().unwrap()).unwrap();
    assert_eq!(body, json!({"shareId": "s1", "text": "hi \"there\""}));
    for request in [
        &redeem,
        &session,
        &submit,
        &requests::stream("s1"),
        &requests::history("s1", "c1"),
        &requests::command_output("s1", "cmd-1"),
    ] {
        assert!(!request.path.contains("secret"), "{}", request.path);
    }
    assert_eq!(
        requests::render("s1", "item/1").path,
        "/api/guest/render?share=s1&item=item%2F1"
    );
    assert_eq!(
        requests::render_grant("s1", "item/1").path,
        "/api/guest/render-grant?share=s1&item=item%2F1"
    );
    assert_eq!(
        requests::render_with_grant("s1", "item/1", "a.b-c_d").path,
        "/api/guest/render?share=s1&item=item%2F1&grant=a.b-c_d"
    );
    assert_eq!(
        requests::history("s1", "c&1").path,
        "/api/guest/history?share=s1&cursor=c%261"
    );
    assert_eq!(
        requests::command_output("s1", "item/1").path,
        "/api/guest/command-output?share=s1&item=item%2F1"
    );
}

#[test]
fn rejections_follow_the_server_body_and_five_hundreds_retry() {
    let body = br#"{"reason":"used","message":"This guest link was already used."}"#;
    assert_eq!(
        rejection(409, body),
        GuestError::Rejected {
            status: 409,
            reason: GuestFailure::Used,
            message: "This guest link was already used.".into()
        }
    );
    // Unreadable 4xx bodies are still terminal, with the TS fallback copy.
    assert_eq!(
        rejection(403, b"<html>"),
        GuestError::Rejected {
            status: 403,
            reason: GuestFailure::Unknown,
            message: "Something went wrong. Try again.".into()
        }
    );
    assert!(matches!(
        rejection(502, b"bad gateway"),
        GuestError::Network(_)
    ));
    assert!(matches!(rejection(500, body), GuestError::Network(_)));
    // Proxy answers that say "later", not "never".
    for status in [408, 425, 429] {
        assert!(
            matches!(rejection(status, b""), GuestError::Network(_)),
            "{status}"
        );
    }
}

fn decode(chunks: &[&[u8]]) -> Vec<Value> {
    let mut decoder = SseDecoder::default();
    chunks
        .iter()
        .flat_map(|chunk| decoder.push(chunk).expect("within limits"))
        .collect()
}

#[test]
fn sse_frames_survive_arbitrary_chunking_and_comments() {
    let wire = b": ping\n\ndata: {\"type\":\"a\"}\n\r\ndata:{\"type\":\"b\"}\r\n\r\nevent: x\ndata: {\"type\":\ndata: 1}\n\n";
    let whole = decode(&[wire]);
    assert_eq!(
        whole,
        vec![
            json!({"type": "a"}),
            json!({"type": "b"}),
            json!({"type": 1})
        ]
    );
    // One byte at a time, which also splits "\r\n" and the multi-byte character below.
    let bytes: Vec<&[u8]> = wire.chunks(1).collect();
    assert_eq!(decode(&bytes), whole);

    let text = "data: {\"text\":\"h\u{e9}llo \u{1f600}\"}\n\n".as_bytes();
    let bytes: Vec<&[u8]> = text.chunks(1).collect();
    assert_eq!(
        decode(&bytes),
        vec![json!({"text": "h\u{e9}llo \u{1f600}"})]
    );
}

#[test]
fn sse_ignores_unparseable_frames_and_a_byte_order_mark_and_unterminated_tail() {
    let got = decode(&[b"\xef\xbb\xbfdata: not json\n\ndata: {\"ok\":true}\n\ndata: {\"lost\":1}"]);
    assert_eq!(got, vec![json!({"ok": true})]);
}

enum Reply {
    /// A 200 with a page, as an SPA fallback or a captive portal answers.
    Html,
    Plain(u16, &'static str),
    Stream(u16, Vec<Result<Vec<u8>, GuestError>>),
}

struct Backend {
    replies: RefCell<VecDeque<Reply>>,
    seen: RefCell<Vec<GuestRequest>>,
    dropped: Rc<RefCell<bool>>,
    slept: RefCell<Vec<u64>>,
}

struct Chunks {
    chunks: VecDeque<Result<Vec<u8>, GuestError>>,
    dropped: Rc<RefCell<bool>>,
}
impl GuestChunks for Chunks {
    fn next(&mut self) -> GuestFuture<'_, Option<Vec<u8>>> {
        let next = self.chunks.pop_front();
        Box::pin(async move { next.transpose() })
    }
}
impl Drop for Chunks {
    fn drop(&mut self) {
        *self.dropped.borrow_mut() = true;
    }
}

impl GuestHttp for Backend {
    fn send(&self, request: GuestRequest) -> GuestFuture<'_, GuestResponse> {
        self.seen.borrow_mut().push(request);
        let reply = self.replies.borrow_mut().pop_front();
        Box::pin(async move {
            match reply {
                Some(Reply::Plain(status, body)) => Ok(GuestResponse {
                    status,
                    body: body.as_bytes().to_vec(),
                    retry_after: None,
                }),
                _ => Err(GuestError::Network("offline".into())),
            }
        })
    }
    fn open(&self, request: GuestRequest) -> GuestFuture<'_, GuestStreamResponse> {
        self.seen.borrow_mut().push(request);
        let reply = self.replies.borrow_mut().pop_front();
        let dropped = self.dropped.clone();
        Box::pin(async move {
            match reply {
                Some(Reply::Html) => Ok(GuestStreamResponse {
                    status: 200,
                    content_type: Some("text/html".into()),
                    retry_after: None,
                    chunks: Box::new(Chunks {
                        chunks: VecDeque::from([Ok(b"<html>".to_vec())]),
                        dropped,
                    }),
                }),
                Some(Reply::Stream(status, chunks)) => Ok(GuestStreamResponse {
                    status,
                    content_type: Some("text/event-stream".into()),
                    retry_after: None,
                    chunks: Box::new(Chunks {
                        chunks: chunks.into(),
                        dropped,
                    }),
                }),
                Some(Reply::Plain(status, body)) => Ok(GuestStreamResponse {
                    status,
                    content_type: Some("application/json".into()),
                    retry_after: None,
                    chunks: Box::new(Chunks {
                        chunks: VecDeque::from([Ok(body.as_bytes().to_vec())]),
                        dropped,
                    }),
                }),
                None => Err(GuestError::Network("offline".into())),
            }
        })
    }
    fn sleep(&self, millis: u64) -> LocalBoxFuture<'_, ()> {
        self.slept.borrow_mut().push(millis);
        Box::pin(async {})
    }
    fn origin(&self) -> Option<String> {
        Some("https://guest.example".into())
    }
}

fn transport(replies: Vec<Reply>) -> (HttpGuestTransport<Rc<Backend>>, Rc<Backend>) {
    let backend = Rc::new(Backend {
        replies: RefCell::new(replies.into()),
        seen: RefCell::default(),
        dropped: Rc::default(),
        slept: RefCell::default(),
    });
    (HttpGuestTransport::new(backend.clone()), backend)
}

#[test]
fn transport_maps_statuses_and_delivers_stream_frames_incrementally() {
    let (transport, backend) = transport(vec![
        Reply::Plain(204, ""),
        Reply::Plain(403, r#"{"reason":"inactive","message":"gone"}"#),
        Reply::Plain(204, ""),
        Reply::Plain(502, "oops"),
        Reply::Stream(
            200,
            vec![
                Ok(b": ping\n\ndata: {\"type\":\"view\"}\n".to_vec()),
                Ok(b"\ndata: {\"type\":\"ended\"}\n\n".to_vec()),
                Err(GuestError::Network("reset".into())),
            ],
        ),
        Reply::Plain(403, r#"{"reason":"invalid","message":"no"}"#),
    ]);
    block_on(async {
        assert_eq!(transport.redeem("c.s", "Alex").await, Ok(()));
        assert!(matches!(
            transport.session("s1").await,
            Err(GuestError::Rejected {
                reason: GuestFailure::Inactive,
                ..
            })
        ));
        assert_eq!(transport.submit("s1", "hello").await, Ok(()));
        assert!(matches!(
            transport.submit("s1", "hello").await,
            Err(GuestError::Network(_))
        ));
        let mut stream = transport.open_stream("s1").await.unwrap();
        assert_eq!(stream.next().await, Ok(Some(json!({"type": "view"}))));
        assert_eq!(stream.next().await, Ok(Some(json!({"type": "ended"}))));
        // A dropped connection is a network failure, not a clean close.
        assert!(matches!(stream.next().await, Err(GuestError::Network(_))));
        assert!(!*backend.dropped.borrow());
        drop(stream);
        assert!(
            *backend.dropped.borrow(),
            "dropping releases the connection"
        );
        // A terminal rejection arrives as the open error, with the body read for its reason.
        assert!(matches!(
            transport.open_stream("s1").await,
            Err(GuestError::Rejected {
                reason: GuestFailure::Invalid,
                ..
            })
        ));
        transport.sleep(750).await;
    });
    assert_eq!(*backend.slept.borrow(), vec![750]);
    assert_eq!(backend.seen.borrow().len(), 6);
}

#[test]
fn a_clean_end_of_stream_is_none() {
    let (transport, _) = transport(vec![Reply::Stream(
        200,
        vec![Ok(b"data: {\"a\":1}\n\n".to_vec())],
    )]);
    block_on(async {
        let mut stream = transport.open_stream("s1").await.unwrap();
        assert_eq!(stream.next().await, Ok(Some(json!({"a": 1}))));
        assert_eq!(stream.next().await, Ok(None));
    });
}

#[test]
fn the_invite_never_prints_from_a_request() {
    let request = requests::redeem("share_1.secret", "Alex");
    assert!(!format!("{request:?}").contains("secret"));
    assert!(format!("{request:?}").contains("/api/guest/redeem"));
}

#[test]
fn the_decoder_refuses_unbounded_lines_and_events() {
    let mut decoder = SseDecoder::default();
    let line = vec![b'x'; 256 * 1024];
    let mut failed = false;
    for _ in 0..8 {
        failed |= decoder.push(&line).is_err();
    }
    assert!(failed, "a line that never ends is cut off");

    let mut decoder = SseDecoder::default();
    let mut failed = false;
    for _ in 0..64 {
        // Many short data lines of one event that never ends.
        let mut chunk = Vec::new();
        for _ in 0..1024 {
            chunk.extend_from_slice(b"data: 0123456789abcdef\n");
        }
        failed |= decoder.push(&chunk).is_err();
    }
    assert!(failed, "an event that never ends is cut off");

    // A long but bounded event still decodes.
    let mut decoder = SseDecoder::default();
    let body = "y".repeat(200 * 1024);
    let frame = format!("data: {{\"text\":\"{body}\"}}\n\n");
    let got = decoder.push(frame.as_bytes()).expect("within limits");
    assert_eq!(got.len(), 1);
}

#[test]
fn an_unterminated_line_is_scanned_once_so_dripping_bytes_cannot_stall_the_tab() {
    let mut decoder = SseDecoder::default();
    let started = std::time::Instant::now();
    let mut failed_at = None;
    for at in 0..(1024 * 1024 + 8) {
        if decoder.push(b"x").is_err() {
            failed_at = Some(at);
            break;
        }
    }
    assert!(failed_at.is_some(), "the cap trips");
    // Linear work takes milliseconds; the quadratic rescan took tens of seconds.
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn a_ok_response_that_is_not_an_event_stream_ends_the_page_instead_of_retrying() {
    let (transport, _) = transport(vec![Reply::Html]);
    block_on(async {
        assert!(matches!(
            transport.open_stream("s1").await,
            Err(GuestError::Rejected {
                reason: GuestFailure::Invalid,
                ..
            })
        ));
    });
}

#[test]
fn retry_after_header_is_carried_on_retryable_stream_responses() {
    use t3_client::guest::http::{parse_retry_after_ms, rejection_with_retry_after};
    assert_eq!(parse_retry_after_ms("5", None), Some(5_000));
    assert_eq!(parse_retry_after_ms(" 120 ", None), Some(120_000));
    assert_eq!(parse_retry_after_ms("not-a-delay", None), None);
    assert_eq!(
        parse_retry_after_ms("Wed, 21 Oct 2015 07:28:05 GMT", Some(1_445_412_480_000)),
        Some(5_000)
    );
    assert_eq!(
        rejection_with_retry_after(429, b"", Some(5_000)),
        GuestError::RetryAfter {
            millis: 5_000,
            message: "HTTP 429".into(),
        }
    );
    assert_eq!(
        rejection_with_retry_after(503, b"", Some(7_000)),
        GuestError::RetryAfter {
            millis: 7_000,
            message: "HTTP 503".into(),
        }
    );
}

#[test]
fn history_fetches_decodes_pages_and_maps_ts_errors() {
    let page_json = r#"{"snapshotSequence":2,"items":[],"nextCursor":"c2","hasMoreHistory":true}"#;
    let (transport, backend) = transport(vec![
        Reply::Plain(200, page_json),
        Reply::Plain(
            403,
            r#"{"reason":"inactive","message":"This guest link is no longer active."}"#,
        ),
        Reply::Plain(502, "bad gateway"),
        Reply::Plain(200, "{not valid json"),
    ]);
    block_on(async {
        let page = transport.history("s1", "c1").await.unwrap();
        assert!(page.has_more_history);
        assert_eq!(page.next_cursor.as_ref().map(|c| c.0.as_str()), Some("c2"));

        assert_eq!(
            transport.history("s1", "c1").await.unwrap_err(),
            GuestError::Rejected {
                status: 403,
                reason: GuestFailure::Inactive,
                message: "This guest link is no longer active.".into(),
            }
        );
        assert_eq!(
            transport.history("s1", "c1").await.unwrap_err(),
            GuestError::Rejected {
                status: 502,
                reason: GuestFailure::Unknown,
                message: "Could not load earlier turns. Try again.".into(),
            }
        );
        assert_eq!(
            transport.history("s1", "c1").await.unwrap_err(),
            GuestError::Rejected {
                status: 200,
                reason: GuestFailure::Unknown,
                message: "Could not load earlier turns. Try again.".into(),
            }
        );
        assert!(matches!(
            transport.history("s1", "c1").await,
            Err(GuestError::Network(_))
        ));
    });
    assert_eq!(
        backend.seen.borrow()[0].path,
        "/api/guest/history?share=s1&cursor=c1"
    );
}

#[test]
fn command_output_streams_frames_through_open_and_releases_on_drop() {
    let (transport, backend) = transport(vec![Reply::Stream(
        200,
        vec![
            Ok(b"data: {\"kind\":\"replace\",\"text\":\"line 1\\n\",\"truncated\":false,\"running\":true}\n\n".to_vec()),
            Ok(b"data: {\"kind\":\"append\",\"text\":\"line 2\\n\",\"truncated\":false,\"running\":false}\n\n".to_vec()),
        ],
    )]);
    block_on(async {
        let mut stream = transport.command_output("s1", "cmd-1").await.unwrap();
        assert_eq!(
            stream.next().await,
            Ok(Some(
                json!({"kind":"replace","text":"line 1\n","truncated":false,"running":true})
            ))
        );
        assert_eq!(
            stream.next().await,
            Ok(Some(
                json!({"kind":"append","text":"line 2\n","truncated":false,"running":false})
            ))
        );
        assert!(!*backend.dropped.borrow());
        drop(stream);
        assert!(*backend.dropped.borrow());
    });
    assert_eq!(
        backend.seen.borrow()[0].path,
        "/api/guest/command-output?share=s1&item=cmd-1"
    );
}

#[test]
fn files_and_reply_images_resolve_to_the_shares_own_routes() {
    use t3_client::guest::session::GuestClient;
    let (transport, backend) = transport(Vec::new());
    let client = GuestClient::new(Rc::new(transport), "s1", None, |_| {});
    assert_eq!(
        client.attachment_url("a/../b&share=x").as_deref(),
        Some("https://guest.example/api/guest/attachment?share=s1&id=a%2F..%2Fb%26share%3Dx")
    );
    for (source, path) in [
        ("/work/shot.png", "%2Fwork%2Fshot.png"),
        ("/work/my%20shot.png?v=1", "%2Fwork%2Fmy+shot.png"),
        ("file:///work/a%26b.png", "%2Fwork%2Fa%26b.png"),
        ("C:\\work\\a.png", "C%3A%2Fwork%2Fa.png"),
    ] {
        assert_eq!(
            client.image_url(source),
            Some(format!(
                "https://guest.example/api/guest/media?share=s1&path={path}"
            )),
            "{source}"
        );
    }
    for web in ["https://example.com/a.png", "data:image/png;base64,AAAA"] {
        assert_eq!(client.image_url(web).as_deref(), Some(web));
    }
    for nothing in [
        "shot.png",
        "../shot.png",
        "~/shot.png",
        "//server/share/a.png",
        "\\\\server\\share\\a.png",
        "javascript:alert(1)",
        "data:text/html,<script>",
    ] {
        assert_eq!(client.image_url(nothing), None, "{nothing}");
    }
    assert!(backend.seen.borrow().is_empty(), "the platform loads them");
}

fn file(name: &str, content_type: &str, bytes: &[u8]) -> GuestFile {
    GuestFile {
        name: name.into(),
        content_type: content_type.into(),
        bytes: bytes.to_vec(),
    }
}

#[test]
fn a_message_with_files_is_form_data_with_the_share_the_text_and_one_file_part_each() {
    let request = requests::submit_form(
        "s 1",
        "two\nlines",
        vec![
            file("a.png", "image/png", b"\x89PNG"),
            file("b.txt", "", b"hi"),
        ],
    );
    assert_eq!(request.method, GuestMethod::Post);
    assert_eq!(request.path, "/api/guest/messages?share=s+1");
    assert_eq!(request.json, None);
    let form = request.form.as_ref().unwrap();
    assert_eq!(
        form.fields,
        vec![
            ("shareId".to_owned(), "s 1".to_owned()),
            ("text".to_owned(), "two\nlines".to_owned())
        ]
    );
    let (content_type, body) = form.encode("XX");
    assert_eq!(content_type, "multipart/form-data; boundary=XX");
    let mut expected = Vec::new();
    expected.extend_from_slice(
        b"--XX\r\nContent-Disposition: form-data; name=\"shareId\"\r\n\r\ns 1\r\n\
          --XX\r\nContent-Disposition: form-data; name=\"text\"\r\n\r\ntwo\r\nlines\r\n\
          --XX\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.png\"\r\n\
          Content-Type: image/png\r\n\r\n\x89PNG\r\n\
          --XX\r\nContent-Disposition: form-data; name=\"file\"; filename=\"b.txt\"\r\n\
          Content-Type: application/octet-stream\r\n\r\nhi\r\n--XX--\r\n",
    );
    assert_eq!(
        String::from_utf8_lossy(&body),
        String::from_utf8_lossy(&expected)
    );
    assert_eq!(body, expected);
}

#[test]
fn file_names_and_types_cannot_break_out_of_their_header_line() {
    let hostile = file(
        "a\"b\r\nX-Evil: 1\0\x07.txt",
        "text/plain\r\nX-Evil: 2",
        b"x",
    );
    let form = requests::submit_form("s1", "t", vec![hostile])
        .form
        .unwrap();
    let (_, body) = form.encode("XX");
    let text = String::from_utf8_lossy(&body).into_owned();
    // No header line the guest wrote: the quote and the line breaks are escaped as a browser
    // escapes them, and any other control byte, which the owner's parser refuses, is a mark.
    assert!(
        text.contains("filename=\"a%22b%0D%0AX-Evil: 1__.txt\""),
        "{text}"
    );
    assert!(
        text.contains("Content-Type: text/plain%0D%0AX-Evil: 2\r\n"),
        "{text}"
    );
    assert!(!text.contains("\r\nX-Evil"), "{text}");
    assert!(!body.contains(&0) && !body.contains(&7));
    // A backslash is no part of a name the owner's parser can read once it ends one: a name that
    // ends in one never closes its quote there. The server turns every one into `_` anyway, so the
    // page sends that.
    for (name, written) in [
        ("trail\\", "trail_"),
        ("C:\\logs\\\\", "C:_logs__"),
        ("a\\\"b", "a_%22b"),
    ] {
        let form = requests::submit_form("s1", "t", vec![file(name, "text/plain", b"x")])
            .form
            .unwrap();
        let (_, body) = form.encode("XX");
        let text = String::from_utf8_lossy(&body).into_owned();
        assert!(
            text.contains(&format!("filename=\"{written}\"")),
            "{name}: {text}"
        );
        assert!(!text.contains('\\'), "{name}: {text}");
    }
    // Every line break of the text is CRLF, a lone CR or LF included, and the CRLF stays one.
    let form = requests::submit_form("s1", "a\rb\nc\r\nd", vec![])
        .form
        .unwrap();
    let (_, body) = form.encode("XX");
    assert!(String::from_utf8_lossy(&body).contains("\r\n\r\na\r\nb\r\nc\r\nd\r\n"));
}

#[test]
fn the_browsers_form_gets_the_same_names_without_a_backslash() {
    use t3_client::guest::http::browser_file_name;
    assert_eq!(browser_file_name("trail\\"), "trail_");
    assert_eq!(browser_file_name("C:\\logs\\\\x"), "C:_logs__x");
    // The browser escapes the rest itself.
    assert_eq!(browser_file_name("a\"b\n.txt"), "a\"b\n.txt");
}

#[test]
fn a_form_never_prints_its_words_names_or_bytes() {
    let request = requests::submit_form(
        "s1",
        "secret words",
        vec![file("secret-name.txt", "text/plain", b"secret bytes")],
    );
    let shown = format!("{request:?} {:?}", request.form.as_ref().unwrap().files);
    for secret in ["secret words", "secret-name", "secret bytes"] {
        assert!(!shown.contains(secret), "{shown}");
    }
}

#[test]
fn the_transport_posts_files_as_a_form_and_text_alone_as_json() {
    let (transport, backend) = transport(vec![
        Reply::Plain(204, ""),
        Reply::Plain(204, ""),
        Reply::Plain(
            409,
            r#"{"reason":"files_busy","message":"Wait for the owner to answer your earlier messages before you attach more files."}"#,
        ),
        Reply::Plain(
            400,
            r#"{"reason":"unsupported_file","message":"This file cannot be attached. Images must be PNG, JPEG, GIF, or WebP."}"#,
        ),
        Reply::Plain(413, "<html>too big</html>"),
    ]);
    block_on(async {
        assert_eq!(
            transport
                .submit_with_files("s1", "with", vec![file("a.txt", "text/plain", b"x")])
                .await,
            Ok(())
        );
        assert_eq!(
            transport.submit_with_files("s1", "plain", vec![]).await,
            Ok(())
        );
        assert!(matches!(
            transport
                .submit_with_files("s1", "t", vec![file("a.txt", "text/plain", b"x")])
                .await,
            Err(GuestError::Rejected {
                status: 409,
                reason: GuestFailure::FilesBusy,
                message,
                ..
            }) if message == "Wait for the owner to answer your earlier messages before you attach more files."
        ));
        assert!(matches!(
            transport
                .submit_with_files("s1", "t", vec![file("a.svg", "image/svg+xml", b"x")])
                .await,
            Err(GuestError::Rejected {
                reason: GuestFailure::UnsupportedFile,
                ..
            })
        ));
        // A proxy's own refusal has no `{message}`: the page's fallback wording.
        assert!(matches!(
            transport
                .submit_with_files("s1", "t", vec![file("a.txt", "text/plain", b"x")])
                .await,
            Err(GuestError::Rejected { message, .. }) if message == "Something went wrong. Try again."
        ));
    });
    let seen = backend.seen.borrow();
    assert!(seen[0].json.is_none() && seen[0].form.is_some());
    assert!(seen[1].json.is_some() && seen[1].form.is_none());
    assert!(
        seen.iter()
            .all(|request| request.path == "/api/guest/messages?share=s1")
    );
}

/// A frame that sends no cookie is let in by a grant in its address, which only this call gets.
#[test]
fn the_page_frame_address_carries_a_grant_the_session_asked_for() {
    let (transport, backend) = transport(vec![
        Reply::Plain(200, r#"{"grant":"payload.sig+/="}"#),
        Reply::Plain(
            403,
            r#"{"reason":"unavailable","message":"This item is not available."}"#,
        ),
        Reply::Plain(200, r#"{"nothing":true}"#),
        Reply::Plain(200, "<html>"),
        Reply::Plain(503, "busy"),
    ]);
    block_on(async {
        // The address is absolute, on the page's origin, and the grant is escaped like any value.
        assert_eq!(
            transport.render_src("s1", "item/1").await,
            Ok(
                "https://guest.example/api/guest/render?share=s1&item=item%2F1&grant=payload.sig%2B%2F%3D"
                    .to_owned()
            )
        );
        assert_eq!(
            transport.render_src("s1", "item/2").await,
            Err(GuestError::Rejected {
                status: 403,
                reason: GuestFailure::Unavailable,
                message: "This item is not available.".into()
            })
        );
        for body in ["no grant", "not json"] {
            assert!(
                matches!(
                    transport.render_src("s1", "item/3").await,
                    Err(GuestError::Rejected { .. })
                ),
                "{body}"
            );
        }
        assert!(matches!(
            transport.render_src("s1", "item/4").await,
            Err(GuestError::Network(_))
        ));
    });
    let seen = backend.seen.borrow();
    // One request each, to the grant route, with the page's own cookie and nothing in the body.
    assert_eq!(
        seen[0].path,
        "/api/guest/render-grant?share=s1&item=item%2F1"
    );
    assert_eq!(seen[0].method, GuestMethod::Get);
    assert!(seen[0].json.is_none() && seen[0].form.is_none());
}
