#![cfg(all(
    feature = "local-services",
    feature = "workspace",
    feature = "terminal"
))]
#![allow(clippy::unwrap_used)]
mod e_common;
use e_common::*;
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn url(fixture: &Fixture, resource: Value) -> String {
    let (mut socket, mut client) = fixture.socket(&fixture.cookie).await;
    let result = success(
        call(
            &mut socket,
            &mut client,
            "assets.createUrl",
            json!({"resource":resource}),
            false,
        )
        .await,
    );
    socket.close(None).await.unwrap();
    format!(
        "{}{}",
        fixture.base,
        result["relativeUrl"].as_str().unwrap()
    )
}
#[tokio::test]
async fn signed_assets_use_authority_safe_headers_ranges_head_and_descriptor_identity() {
    let fixture = Fixture::new().await;
    std::fs::write(fixture.root.join("video.mp4"), b"0123456789").unwrap();
    std::fs::write(fixture.root.join("index.html"), b"<h1>sandboxed</h1>").unwrap();
    let media = url(
        &fixture,
        json!({"_tag":"media-file","threadId":"thread-e","path":"video.mp4"}),
    )
    .await;
    let response = fixture.http.get(&media).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "video/mp4");
    assert_eq!(response.headers()["cache-control"], "private, no-store");
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    assert!(!response.headers().contains_key("etag"));
    assert_eq!(response.bytes().await.unwrap(), "0123456789");
    for (header, status, expected, content_range) in [
        ("bytes=2-5", 206, "2345", Some("bytes 2-5/10")),
        ("bytes=-3", 206, "789", Some("bytes 7-9/10")),
        ("bytes=8-", 206, "89", Some("bytes 8-9/10")),
        (
            "bytes=0-999999999999999999999999999999999999999999999",
            206,
            "0123456789",
            Some("bytes 0-9/10"),
        ),
        (
            "bytes=999999999999999999999999999999999999999999999-",
            416,
            "",
            Some("bytes */10"),
        ),
        ("bytes=10-", 416, "", Some("bytes */10")),
        ("bytes=-0", 416, "", Some("bytes */10")),
        ("bytes=3-2", 200, "0123456789", None),
        (
            "bytes=999999999999999999999999999999999999999999999-888888888888888888888888888888888888888888888",
            200,
            "0123456789",
            None,
        ),
        ("bytes=0-1,3-4", 200, "0123456789", None),
    ] {
        let response = fixture
            .http
            .get(&media)
            .header("range", header)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{header}");
        assert_eq!(
            response
                .headers()
                .get("content-range")
                .map(|value| value.to_str().unwrap()),
            content_range
        );
        assert_eq!(response.text().await.unwrap(), expected, "{header}");
    }
    let response = fixture
        .http
        .get(&media)
        .header("range", "bytes=0-1")
        .header("if-range", "old-etag")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), "0123456789");
    let response = fixture
        .http
        .head(&media)
        .header("range", "bytes=0-1")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-length"], "10");
    assert!(response.bytes().await.unwrap().is_empty());
    let html = url(
        &fixture,
        json!({"_tag":"workspace-file","threadId":"thread-e","path":"index.html"}),
    )
    .await;
    let response = fixture.http.get(html).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()["content-security-policy"],
        "sandbox allow-scripts; form-action 'none'; frame-src 'none'"
    );
    assert!(!response.headers().contains_key("set-cookie"));
    assert_eq!(response.text().await.unwrap(), "<h1>sandboxed</h1>");
    let outside = fixture.temp.path().join("outside-project");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("favicon.svg"), "<svg>private</svg>").unwrap();
    std::fs::write(fixture.root.join("favicon.svg"), "<svg>authorized</svg>").unwrap();
    let favicon = url(&fixture, json!({"_tag":"project-favicon","cwd":outside})).await;
    let response = fixture.http.get(favicon).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), "<svg>authorized</svg>");
    let expired = fixture.workspace.create_url(decode(json!({"resource":{"_tag":"workspace-file","threadId":"thread-e","path":"index.html"}})), 1).await.unwrap();
    assert_eq!(
        fixture
            .http
            .get(format!("{}{}", fixture.base, expired.relative_url.0))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    let tampered = media.replacen("/api/assets/", "/api/assets/tampered", 1);
    assert_eq!(
        fixture.http.get(tampered).send().await.unwrap().status(),
        404
    );
    // Keep the old inode alive so replacing the file cannot reuse its identity.
    std::fs::rename(fixture.root.join("video.mp4"), fixture.root.join("old.mp4")).unwrap();
    std::fs::write(fixture.root.join("video.mp4"), b"secret replacement").unwrap();
    assert_eq!(fixture.http.get(media).send().await.unwrap().status(), 404);
    fixture.allowed.store(false, Ordering::SeqCst);
    let result = fixture.workspace.create_url(decode(json!({"resource":{"_tag":"workspace-file","threadId":"thread-e","path":"index.html"}})), 1).await;
    assert!(result.is_err(), "minting must re-read the authority");
    fixture.close().await;
}

#[tokio::test]
async fn upload_tokens_bound_raw_bodies_are_idempotent_and_cannot_overwrite() {
    let fixture = Fixture::new().await;
    let (mut socket, mut client) = fixture.socket(&fixture.cookie).await;
    let grant = success(
        call(
            &mut socket,
            &mut client,
            "attachments.createUploadUrl",
            json!({"type":"file","name":"notes.txt","mimeType":"text/plain","sizeBytes":3}),
            false,
        )
        .await,
    );
    let upload_path = grant["relativeUrl"].as_str().unwrap();
    let upload_url = format!("{}{upload_path}", fixture.base);
    assert_eq!(
        fixture
            .http
            .post(format!("{}/api/attachments/upload/invalid", fixture.base))
            .body("abc")
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        fixture
            .http
            .post(&upload_url)
            .body("abcd")
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    let address = fixture.base.strip_prefix("http://").unwrap();
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream.write_all(format!("POST {upload_path} HTTP/1.1\r\nHost: {address}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\nabcd\r\n0\r\n\r\n").as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    for payload in ["abc", "abc"] {
        assert_eq!(
            fixture
                .http
                .post(&upload_url)
                .body(payload)
                .send()
                .await
                .unwrap()
                .status(),
            204
        );
    }
    assert_eq!(
        fixture
            .http
            .post(&upload_url)
            .body("xyz")
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    let asset = url(&fixture, json!({"_tag":"attachment","attachmentId":grant["attachmentId"],"fileName":"report.html","mimeType":"text/html","disposition":"attachment"})).await;
    let response = fixture.http.get(&asset).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()["content-type"],
        "application/octet-stream"
    );
    assert_eq!(
        response.headers()["content-security-policy"],
        "default-src 'none'; sandbox"
    );
    assert_eq!(response.text().await.unwrap(), "abc");
    success(
        call(
            &mut socket,
            &mut client,
            "attachments.delete",
            json!({"attachmentId":grant["attachmentId"]}),
            false,
        )
        .await,
    );
    assert_eq!(fixture.http.get(asset).send().await.unwrap().status(), 404);
    socket.close(None).await.unwrap();
    fixture.close().await;
}

const APP_HTML: &str = concat!(
    "<!DOCTYPE html>",
    "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; script-src 'unsafe-inline'; frame-src https://frame.example\">",
    "<script>vendor()</script><p>☃</p>"
);

#[tokio::test]
async fn signed_mcp_app_get_and_head_preserve_csp_and_bootstrap_before_vendor_scripts() {
    let fixture = Fixture::new().await;
    let (mut socket, mut client) = fixture.socket(&fixture.cookie).await;
    let html_grant = success(
        call(
            &mut socket,
            &mut client,
            "attachments.createUploadUrl",
            json!({"type":"file","name":"app.html","mimeType":"text/html","sizeBytes":APP_HTML.len()}),
            false,
        )
        .await,
    );
    assert_eq!(
        fixture
            .http
            .post(format!(
                "{}{}",
                fixture.base,
                html_grant["relativeUrl"].as_str().unwrap()
            ))
            .body(APP_HTML)
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    let mcp_app = url(&fixture, json!({"_tag":"attachment","attachmentId":html_grant["attachmentId"],"mimeType":"text/html","disposition":"inline","renderIntent":"mcp-app"})).await;
    let direct_http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    for (intent, url) in [
        ("mcp-app", mcp_app.clone()),
        ("html-render", url(&fixture, json!({"_tag":"attachment","attachmentId":html_grant["attachmentId"],"mimeType":"text/html","disposition":"inline","renderIntent":"html-render"})).await),
    ] {
        assert!(url.ends_with("?t3-guest=1"), "{intent}");
        for method in [reqwest::Method::GET, reqwest::Method::HEAD] {
        let response = direct_http
            .request(method.clone(), &url)
            .header("range", "bytes=0-1")
            .header("accept-encoding", "identity")
            .header("cookie", "t3_fixture=ignored")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{method}");
        let headers = response.headers();
        assert!(!headers.contains_key("set-cookie"));
        assert_eq!(
            headers["content-security-policy"],
            "sandbox allow-scripts; form-action 'none'; frame-src 'none'"
        );
        assert_eq!(headers["content-type"], "text/html; charset=utf-8");
        for header in ["etag", "last-modified", "content-range"] {
            assert!(!headers.contains_key(header), "{header}");
        }
        let size = headers
            .get("content-length")
            .unwrap_or_else(|| panic!("{method} must report the transformed length: {headers:?}"))
            .to_str()
            .unwrap()
            .parse::<usize>()
            .unwrap();
        assert!(size > APP_HTML.len());
        let body = response.text().await.unwrap();
        if method == reqwest::Method::HEAD {
            assert!(body.is_empty());
        } else {
            let (prefix, rest) = APP_HTML.split_once("<script>").unwrap();
            assert_eq!(size, body.len());
            if intent == "mcp-app" {
                    assert!(body.starts_with(prefix));
                } else {
                    assert!(body.starts_with("<!DOCTYPE html><script>"));
                }
            assert!(body.ends_with(&format!("<script>{rest}")));
            let channel = body.find("location.href.split(\"#\")[0]").unwrap();
            assert!(channel < body.find("<script>vendor()").unwrap());
            if intent == "mcp-app" {
                let cookie = body.find("void document.cookie").unwrap();
                let theme = body.find("t3-color-scheme").unwrap();
                assert!(prefix.len() < channel && channel < cookie && cookie < theme);
                assert!(theme < body.find("<script>vendor()").unwrap());
            }
        }
        }
    }
    let tampered = mcp_app.replacen("/api/assets/", "/api/assets/tampered", 1);
    let response = fixture
        .http
        .get(tampered)
        .header("cookie", &fixture.cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
    assert!(!response.headers().contains_key("set-cookie"));
    socket.close(None).await.unwrap();
    fixture.close().await;
}

async fn mcp_app_file_response(
    bytes: &[u8],
    download: bool,
    intent: Option<&str>,
) -> (tempfile::TempDir, axum::response::Response) {
    guest_file_response(bytes, download, intent, &axum::http::Method::GET).await
}

async fn guest_file_response(
    bytes: &[u8],
    download: bool,
    intent: Option<&str>,
    method: &axum::http::Method,
) -> (tempfile::TempDir, axum::response::Response) {
    use t3_server::handlers::workspace_terminal::asset_response;
    use t3_workspace::assets::{OpenMediaFile, ResolvedAsset};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().canonicalize().unwrap().join("app.html");
    std::fs::write(&path, bytes).unwrap();
    let file = OpenMediaFile::open(&path, None).unwrap().unwrap();
    let response = asset_response(
        ResolvedAsset::File {
            path,
            download,
            file_name: Some("app.html".into()),
            mime_type: Some("text/html".into()),
            file,
            render_intent: intent.map(str::to_owned),
        },
        method,
        &axum::http::HeaderMap::new(),
    )
    .await
    .unwrap();
    (directory, response)
}

#[tokio::test]
async fn mcp_app_snapshot_limits_bytes_read() {
    let bytes = vec![b'x'; 5 * 1024 * 1024 + 128 * 1024 + 1];
    let (_directory, response) = mcp_app_file_response(&bytes, false, Some("mcp-app")).await;
    assert_eq!(response.status(), 413);
    assert!(!response.headers().contains_key("set-cookie"));
    let body = axum::body::to_bytes(response.into_body(), 1024)
        .await
        .unwrap();
    assert_eq!(body, "MCP app is too large to preview.");
}

#[tokio::test]
async fn published_html_renders_up_to_the_publish_limit_are_served() {
    // t3-preview publishes pages up to 25 MiB and the TypeScript server streams them without a cap.
    let mut bytes = b"<!doctype html><main>".to_vec();
    bytes.resize(6 * 1024 * 1024, b'x');
    let (_directory, response) = mcp_app_file_response(&bytes, false, Some("html-render")).await;
    assert_eq!(response.status(), 200);

    let bytes = vec![b'x'; 25 * 1024 * 1024 + 1];
    let (_directory, response) = mcp_app_file_response(&bytes, false, Some("html-render")).await;
    assert_eq!(response.status(), 413);
    let body = axum::body::to_bytes(response.into_body(), 1024)
        .await
        .unwrap();
    assert_eq!(body, "HTML render is too large to preview.");
}

/// MEDIUM-2 of the T06 re-review: the route read a 25 MiB file into a `Vec`, copied it into a `String`
/// and held it until the client drained it, for GET and HEAD alike. Only the leading bytes the bootstrap
/// is spliced into may be held; the rest streams from the file.
#[tokio::test]
async fn large_guest_documents_stream_instead_of_buffering() {
    use futures::StreamExt;
    const MIB: usize = 1024 * 1024;
    // Large enough that a full copy is unmistakable, small enough to keep the test quick.
    for (intent, size) in [("html-render", 25 * MIB), ("mcp-app", 5 * MIB)] {
        let mut bytes = b"<!doctype html><main>".to_vec();
        bytes.resize(size, b'x');
        let (_directory, response) = mcp_app_file_response(&bytes, false, Some(intent)).await;
        assert_eq!(response.status(), 200, "{intent}");
        let length: usize = response.headers()["content-length"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        let mut stream = response.into_body().into_data_stream();
        let (mut total, mut largest) = (0, 0);
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.unwrap();
            total += chunk.len();
            largest = largest.max(chunk.len());
        }
        assert_eq!(total, length, "{intent}: content-length is exact");
        assert!(total > size, "{intent}: the bootstrap is spliced in");
        assert!(
            largest <= 256 * 1024,
            "{intent}: a {largest} byte chunk means the document was buffered"
        );
    }
}

#[tokio::test]
async fn head_for_a_guest_document_reports_the_exact_length_without_a_body() {
    use axum::http::Method;
    let mut large = b"\xEF\xBB\xBF  <!DocType html >".to_vec();
    large.resize(25 * 1024 * 1024, b'y');
    let mut large_app = large.clone();
    large_app.truncate(5 * 1024 * 1024);
    let mut invalid = b"<!doctype html><p>".to_vec();
    invalid.extend_from_slice(&[0xff, 0xfe, b'z']);
    for (intent, bytes) in [
        ("html-render", large.clone()),
        ("mcp-app", large_app),
        ("html-render", invalid.clone()),
        ("html-render", Vec::new()),
        ("mcp-app", invalid),
    ] {
        let (_get_directory, get) =
            guest_file_response(&bytes, false, Some(intent), &Method::GET).await;
        let (_head_directory, head) =
            guest_file_response(&bytes, false, Some(intent), &Method::HEAD).await;
        assert_eq!(get.status(), 200);
        assert_eq!(head.status(), 200);
        let head_length = head.headers()["content-length"].clone();
        assert_eq!(head_length, get.headers()["content-length"], "{intent}");
        let head_body = axum::body::to_bytes(head.into_body(), 1024).await.unwrap();
        assert!(head_body.is_empty(), "{intent}: HEAD has no body");
        let get_body = axum::body::to_bytes(get.into_body(), 64 * 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(
            head_length.to_str().unwrap(),
            get_body.len().to_string(),
            "{intent}"
        );
    }
}

#[tokio::test]
async fn invalid_utf8_after_the_prefix_reaches_the_browser_unchanged() {
    // The old path rewrote every invalid byte to U+FFFD while copying the whole file.
    let mut bytes = b"<!doctype html><p>".to_vec();
    bytes.extend_from_slice(&[0xff, 0xfe, b'z']);
    let (_directory, response) = mcp_app_file_response(&bytes, false, Some("html-render")).await;
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    assert!(body.ends_with(&[b'<', b'p', b'>', 0xff, 0xfe, b'z']));
}

#[tokio::test]
async fn html_render_channel_precedes_document_markup() {
    let original = b"<!doctype html><base href=\"https://example.test/\"><script>vendor()</script><head></head>";
    let (_directory, response) = mcp_app_file_response(original, false, Some("html-render")).await;
    assert_eq!(response.status(), 200);
    let bytes = axum::body::to_bytes(response.into_body(), 128 * 1024)
        .await
        .unwrap();
    let body = std::str::from_utf8(&bytes).unwrap();
    assert!(body.starts_with("<!doctype html><script>"));
    assert!(body.find("nshGuestHello").unwrap() < body.find("<base ").unwrap());
    assert!(body.ends_with(std::str::from_utf8(&original[15..]).unwrap()));
}

#[tokio::test]
async fn mcp_app_downloads_and_inline_html_without_the_exact_intent_keep_original_bytes() {
    for (download, intent) in [
        (true, Some("mcp-app")),
        (false, None),
        (false, Some("other")),
    ] {
        let (_directory, response) =
            mcp_app_file_response(APP_HTML.as_bytes(), download, intent).await;
        assert_eq!(response.status(), 200);
        assert!(!response.headers().contains_key("set-cookie"));
        if download {
            assert_eq!(
                response.headers()["content-security-policy"],
                "default-src 'none'; sandbox"
            );
            assert_eq!(
                response.headers()["content-type"],
                "application/octet-stream"
            );
        } else {
            assert_eq!(
                response.headers()["content-security-policy"],
                "sandbox allow-scripts; form-action 'none'; frame-src 'none'"
            );
        }
        let body = axum::body::to_bytes(response.into_body(), APP_HTML.len())
            .await
            .unwrap();
        assert_eq!(body, APP_HTML);
    }
}

#[test]
fn download_names_do_not_inject_headers_and_preserve_unicode_with_rfc5987() {
    use t3_server::handlers::workspace_terminal::download_disposition;
    assert_eq!(download_disposition(None), "attachment");
    assert_eq!(
        download_disposition(Some("a\"\r\n\\b.txt")),
        "attachment; filename=\"a____b.txt\""
    );
    assert_eq!(
        download_disposition(Some("résumé (1).pdf")),
        "attachment; filename=\"r_sum_ (1).pdf\"; filename*=UTF-8''r%C3%A9sum%C3%A9%20%281%29.pdf"
    );
}
