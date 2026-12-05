use std::collections::BTreeMap;

use futures::executor::block_on;

use super::*;
use crate::{
    platform::{Credentials, HttpResponse, PlatformError},
    preview::media_actions::{MediaKind, MediaSource},
    testing::FakePlatform,
};

fn source(src: Option<&str>, asset: Option<MediaAsset>) -> MediaSource {
    MediaSource {
        kind: MediaKind::Image,
        name: "shot.png".into(),
        src: src.map(str::to_owned),
        reference: None,
        can_open_file: false,
        asset,
    }
}

#[test]
fn an_action_reads_the_asset_first_then_only_inline_or_web_sources() {
    let asset = MediaAsset {
        environment: crate::types::EnvironmentId("env".into()),
        resource: t3_contracts::assets::AssetResource::MediaFile {
            thread_id: crate::types::ThreadId("thread".into()),
            path: t3_contracts::base_schemas::TrimmedNonEmptyString("/repo/a.png".into()),
            disposition: None,
            host_only: None,
        },
    };
    assert_eq!(
        media_read(&source(
            Some("https://a.example/a.png"),
            Some(asset.clone())
        )),
        Ok(MediaRead::Asset(asset))
    );
    assert_eq!(
        media_read(&source(Some("DATA:image/png;base64,AA=="), None)),
        Ok(MediaRead::Inline("DATA:image/png;base64,AA==".into()))
    );
    assert_eq!(
        media_read(&source(Some("HTTPS://a.example/a.png"), None)),
        Ok(MediaRead::Web("HTTPS://a.example/a.png".into()))
    );
    let ipv6 = "http://[::1]:8080/a.png?by=@reader";
    assert_eq!(
        media_read(&source(Some(ipv6), None)),
        Ok(MediaRead::Web(ipv6.into()))
    );
    // Whatever else a page or reply names is never read.
    for hostile in [
        "file:///etc/passwd",
        "blob:https://a.example/1",
        "javascript:alert(1)",
        "/etc/passwd",
        "../../secret.png",
        "t3://app/x",
    ] {
        assert_eq!(
            media_read(&source(Some(hostile), None)),
            Err(UNAVAILABLE),
            "{hostile}"
        );
    }
    assert_eq!(media_read(&source(None, None)), Err(UNAVAILABLE));
}

const NON_WEB_MEDIA_URLS: &[&str] = &[
    "///etc/passwd",
    "//cdn.example/a.png",
    "https:///etc/passwd",
    "https:/a.example/a.png",
    "https:a.example/a.png",
    r"https://\a.example/a.png",
    "https://",
    "https://?a.example",
    "https://user:pass@a.example/a.png",
    "https://user@a.example/a.png",
    "https://:pass@a.example/a.png",
    "https://@a.example/a.png",
];

#[test]
fn media_actions_require_an_explicit_web_address_without_userinfo() {
    let accepted: Vec<_> = NON_WEB_MEDIA_URLS
        .iter()
        .filter(|src| media_read(&source(Some(src), None)) != Err(UNAVAILABLE))
        .collect();
    assert!(
        accepted.is_empty(),
        "accepted invalid media sources: {accepted:?}"
    );
}

#[test]
fn invalid_web_media_addresses_never_reach_the_platform() {
    let mut sent = Vec::new();
    for &url in NON_WEB_MEDIA_URLS {
        let platform = FakePlatform::default();
        platform.push_http(answer(200, Some("image/png"), b"png"));
        let result = block_on(web_media_bytes(&platform, url, 10));
        if result != Err(UNAVAILABLE.to_owned()) || !platform.http_requests().is_empty() {
            sent.push((url, result, platform.http_requests().len()));
        }
    }
    assert!(
        sent.is_empty(),
        "unexpected web reads (source, result, requests): {sent:?}"
    );
}

#[test]
fn inline_media_decodes_both_encodings_within_its_bound() {
    assert_eq!(
        data_url_bytes("data:image/png;base64,aGk=#frag", 10),
        Ok(b"hi".to_vec())
    );
    // Escaped base64 and ASCII whitespace, as `atob(decodeURIComponent(payload))` reads them.
    assert_eq!(
        data_url_bytes("data:image/png;BASE64,aG%6B%3D%0A", 10),
        Ok(b"hi".to_vec())
    );
    // Raw bytes: `%89` is one byte, not UTF-8.
    assert_eq!(
        data_url_bytes("data:image/png,%89PNG", 10),
        Ok(vec![0x89, b'P', b'N', b'G'])
    );
    assert_eq!(
        data_url_bytes("data:image/png;base64", 10),
        Err(UNDECODABLE)
    );
    assert_eq!(
        data_url_bytes("data:image/png;base64,!!!", 10),
        Err(UNDECODABLE)
    );
    assert_eq!(data_url_bytes("https://a.example/,x", 10), Err(UNDECODABLE));
    // One byte over the bound, in each encoding, decoded or refused unread.
    assert_eq!(data_url_bytes("data:,12345678901", 10), Err(TOO_LARGE));
    assert_eq!(
        data_url_bytes(&format!("data:;base64,{}", STANDARD.encode([0; 11])), 10),
        Err(TOO_LARGE)
    );
    assert_eq!(
        data_url_bytes(&format!("data:;base64,{}", "A".repeat(1 << 20)), 10),
        Err(TOO_LARGE)
    );
    assert_eq!(
        data_url_bytes(&format!("data:;base64,{}", STANDARD.encode([7; 10])), 10),
        Ok(vec![7; 10])
    );
}

fn answer(status: u16, mime: Option<&str>, body: &[u8]) -> Result<HttpResponse, PlatformError> {
    let mut headers = BTreeMap::new();
    if let Some(mime) = mime {
        headers.insert("Content-Type".to_owned(), mime.to_owned());
    }
    Ok(HttpResponse {
        status,
        headers,
        body: body.to_vec(),
    })
}

#[test]
fn a_web_read_is_one_bounded_cookieless_get_that_refuses_pages_and_failures() {
    let platform = FakePlatform::default();
    platform.push_http(answer(200, Some("image/png"), b"png"));
    assert_eq!(
        block_on(web_media_bytes(&platform, "https://a.example/a.png", 10)),
        Ok(b"png".to_vec())
    );
    let sent = platform.http_requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, "GET");
    assert!(matches!(sent[0].credentials, Credentials::Omit));
    assert_eq!(sent[0].max_response_bytes, 10);

    platform.push_http(answer(200, Some("Text/HTML; charset=utf-8"), b"<html>"));
    assert_eq!(
        block_on(web_media_bytes(&platform, "https://a.example/a.png", 10)),
        Err(WEB_PAGE.to_owned())
    );
    platform.push_http(answer(404, None, b""));
    assert_eq!(
        block_on(web_media_bytes(&platform, "https://a.example/a.png", 10)),
        Err("The file could not be fetched (HTTP 404).".to_owned())
    );
    platform.push_http(Err(PlatformError::Network("refused".into())));
    assert_eq!(
        block_on(web_media_bytes(&platform, "https://a.example/a.png", 10)),
        Err(UNREACHABLE.to_owned())
    );
    platform.push_http(answer(200, Some("image/png"), &[0; 11]));
    assert_eq!(
        block_on(web_media_bytes(&platform, "https://a.example/a.png", 10)),
        Err(TOO_LARGE.to_owned())
    );
    // Not a web address: nothing is sent.
    let before = platform.http_requests().len();
    for url in ["file:///etc/passwd", "ftp://a.example/a.png", "not a url"] {
        assert_eq!(
            block_on(web_media_bytes(&platform, url, 10)),
            Err(UNAVAILABLE.to_owned())
        );
    }
    assert_eq!(platform.http_requests().len(), before);
}

#[test]
fn a_web_read_refuses_html_in_either_position_of_joined_content_types() {
    let platform = FakePlatform::default();
    let content_types = [
        "text/html, image/png",
        "image/png, text/html",
        "image/png; setting=1, Text/HTML; charset=utf-8",
    ];
    let results = content_types.map(|content_type| {
        platform.push_http(answer(200, Some(content_type), b"<html>"));
        block_on(web_media_bytes(&platform, "https://a.example/a.png", 10))
    });
    assert_eq!(results, content_types.map(|_| Err(WEB_PAGE.to_owned())));
}
