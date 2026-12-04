//! Byte ranges on the signed workspace asset route, as `assetFileResponse` and `assetByteRange`
//! in apps/server/src/http.ts answer them: one `bytes=` range, 416 with `bytes */<size>` when it
//! cannot be satisfied, and a full 200 for anything malformed. The large-text viewer
//! (apps/web/src/components/files/largeText.worker.ts) reads files past 1 MB through this route,
//! so the ranges run on sparse files past 1 MB and 100 MB, and on paths that try to leave the
//! workspace.
#![cfg(all(
    feature = "local-services",
    feature = "workspace",
    feature = "terminal"
))]
#![allow(clippy::unwrap_used)]
mod e_common;
use e_common::*;
use reqwest::header::HeaderValue;
use serde_json::{Value, json};
use std::io::{Seek, SeekFrom, Write};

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

/// WorkspaceLargeTextPreview's resource: the file as a download.
fn large_text(path: &str) -> Value {
    json!({"_tag":"media-file","threadId":"thread-e","path":path,"disposition":"attachment"})
}

/// A sparse file of `len` bytes that holds `head` and `tail` and nothing else on disk.
fn sparse(path: &std::path::Path, len: u64, head: &[u8], tail: &[u8]) {
    let mut file = std::fs::File::create(path).unwrap();
    file.write_all(head).unwrap();
    file.set_len(len).unwrap();
    file.seek(SeekFrom::Start(len - tail.len() as u64)).unwrap();
    file.write_all(tail).unwrap();
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

struct Answer {
    status: u16,
    content_range: Option<String>,
    content_length: Option<String>,
    body: Vec<u8>,
}

async fn get(fixture: &Fixture, url: &str, ranges: &[HeaderValue]) -> Answer {
    let mut request = fixture.http.get(url);
    for range in ranges {
        // `header` appends, so two ranges arrive as two header lines.
        request = request.header("range", range.clone());
    }
    let response = request.send().await.unwrap();
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .map(|value| value.to_str().unwrap().to_owned())
    };
    Answer {
        status: response.status().as_u16(),
        content_range: header("content-range"),
        content_length: header("content-length"),
        body: {
            assert_eq!(response.headers()["accept-ranges"], "bytes");
            response.bytes().await.unwrap().to_vec()
        },
    }
}

#[tokio::test]
async fn malformed_and_repeated_ranges_answer_the_whole_file_as_node_reads_them() {
    let fixture = Fixture::new().await;
    std::fs::write(fixture.root.join("notes.txt"), b"0123456789").unwrap();
    let asset = url(&fixture, large_text("notes.txt")).await;
    let full = |answer: &Answer, header: &str| {
        assert_eq!(answer.status, 200, "{header}");
        assert_eq!(answer.content_range, None, "{header}");
        assert_eq!(answer.body, b"0123456789", "{header}");
    };
    // Node joins repeated headers with ", ", which the TypeScript pattern never matches.
    for pair in [
        ["bytes=0-1", "bytes=2-3"],
        ["bytes=0-1", "bytes=0-1"],
        ["bytes=0-1", "bytes=99-"],
    ] {
        let ranges = pair.map(HeaderValue::from_static);
        full(&get(&fixture, &asset, &ranges).await, &pair.join(" + "));
    }
    for header in [
        "bytes =0-1",
        "bytes= 0-1",
        "bytes=0 -1",
        "bytes=0- 1",
        "bytes=0-1,",
        "bytes=0-1,2-3",
        "bytes=0-1;",
        "bytes=+0-1",
        "bytes=0x1-2",
        "bytes=1--2",
        "bytes=--1",
        "bytes=-",
        "bytes=",
        "bytes",
        "items=0-1",
        "bytes:0-1",
        "bytes=3-2",
        "bytes=1e3-",
        "bytes=0-1 bytes=2-3",
    ] {
        full(
            &get(&fixture, &asset, &[HeaderValue::from_static(header)]).await,
            header,
        );
    }
    // Header bytes past ASCII are latin1 to Node; only String#trim's no-break space is dropped.
    for (raw, status, body) in [
        (&b"\xa0bytes=0-1\xa0"[..], 206, &b"01"[..]),
        (b"bytes=0-1\xa0\xa0", 206, b"01"),
        (b"bytes=0\xa0-1", 200, b"0123456789"),
        (b"bytes=0-1\xa0x", 200, b"0123456789"),
        (b"bytes=0-1\xc2\xa0", 200, b"0123456789"),
        (b"bytes=\xd9\xa0-1", 200, b"0123456789"),
    ] {
        let answer = get(&fixture, &asset, &[HeaderValue::from_bytes(raw).unwrap()]).await;
        assert_eq!(
            (answer.status, &answer.body[..]),
            (status, body),
            "{}",
            raw.escape_ascii()
        );
    }
    fixture.close().await;
}

#[tokio::test]
async fn satisfiable_and_unsatisfiable_ranges_follow_asset_byte_range() {
    let fixture = Fixture::new().await;
    std::fs::write(fixture.root.join("notes.txt"), b"0123456789").unwrap();
    std::fs::write(fixture.root.join("empty.txt"), b"").unwrap();
    let asset = url(&fixture, large_text("notes.txt")).await;
    for (header, status, range, body) in [
        ("bytes=0-0", 206, Some("bytes 0-0/10"), &b"0"[..]),
        ("BYTES=2-5", 206, Some("bytes 2-5/10"), b"2345"),
        (
            "bytes=0-268435456",
            206,
            Some("bytes 0-9/10"),
            b"0123456789",
        ),
        (
            "bytes=0000000000000000000000000000000000000000002-3",
            206,
            Some("bytes 2-3/10"),
            b"23",
        ),
        (
            "bytes=3-18446744073709551616",
            206,
            Some("bytes 3-9/10"),
            b"3456789",
        ),
        // A suffix longer than the file is the whole file (RFC 9110 §14.1.3), as in TypeScript.
        ("bytes=-11", 206, Some("bytes 0-9/10"), b"0123456789"),
        (
            "bytes=-18446744073709551616",
            206,
            Some("bytes 0-9/10"),
            b"0123456789",
        ),
        ("bytes=-0", 416, Some("bytes */10"), b""),
        ("bytes=-000", 416, Some("bytes */10"), b""),
        ("bytes=10-", 416, Some("bytes */10"), b""),
        ("bytes=10-10", 416, Some("bytes */10"), b""),
        ("bytes=18446744073709551615-", 416, Some("bytes */10"), b""),
        (
            "bytes=18446744073709551616-18446744073709551617",
            416,
            Some("bytes */10"),
            b"",
        ),
    ] {
        let answer = get(&fixture, &asset, &[HeaderValue::from_static(header)]).await;
        assert_eq!(answer.status, status, "{header}");
        assert_eq!(answer.content_range.as_deref(), range, "{header}");
        assert_eq!(answer.body, body, "{header}");
        if status == 206 {
            assert_eq!(
                answer.content_length,
                Some(body.len().to_string()),
                "{header}"
            );
        }
    }
    // The worker's empty-file signal: 416 with `bytes */0`.
    let empty = url(&fixture, large_text("empty.txt")).await;
    let answer = get(
        &fixture,
        &empty,
        &[HeaderValue::from_static("bytes=0-268435456")],
    )
    .await;
    assert_eq!(answer.status, 416);
    assert_eq!(answer.content_range.as_deref(), Some("bytes */0"));
    fixture.close().await;
}

#[tokio::test]
async fn ranges_read_past_one_and_one_hundred_megabytes_of_sparse_files() {
    let fixture = Fixture::new().await;
    const MB: u64 = 1024 * 1024;
    let past_one = MB + 1;
    sparse(&fixture.root.join("one.log"), past_one, b"head\n", b"Z");
    let big = 150_000_000_u64;
    sparse(
        &fixture.root.join("big.log"),
        big,
        b"first line\n",
        b"last line\n",
    );
    let huge = 300_000_000_u64;
    sparse(&fixture.root.join("huge.log"), huge, b"x", b"y");

    let one = url(&fixture, large_text("one.log")).await;
    let answer = get(
        &fixture,
        &one,
        &[HeaderValue::from_static("bytes=1048576-1048576")],
    )
    .await;
    assert_eq!((answer.status, &answer.body[..]), (206, &b"Z"[..]));
    assert_eq!(
        answer.content_range.as_deref(),
        Some("bytes 1048576-1048576/1048577")
    );
    let answer = get(&fixture, &one, &[HeaderValue::from_static("bytes=-5")]).await;
    assert_eq!(answer.body, b"\0\0\0\0Z");

    let big_url = url(&fixture, large_text("big.log")).await;
    let head = fixture.http.head(&big_url).send().await.unwrap();
    assert_eq!(head.status(), 200);
    assert_eq!(head.headers()["content-length"], big.to_string());
    let answer = get(
        &fixture,
        &big_url,
        &[HeaderValue::from_static("bytes=149999990-")],
    )
    .await;
    assert_eq!(answer.status, 206);
    assert_eq!(answer.body, b"last line\n");
    assert_eq!(
        answer.content_range.as_deref(),
        Some("bytes 149999990-149999999/150000000")
    );
    let answer = get(&fixture, &big_url, &[HeaderValue::from_static("bytes=-10")]).await;
    assert_eq!(answer.body, b"last line\n");
    let answer = get(
        &fixture,
        &big_url,
        &[HeaderValue::from_static("bytes=150000000-")],
    )
    .await;
    assert_eq!(answer.status, 416);
    assert_eq!(answer.content_range.as_deref(), Some("bytes */150000000"));
    let answer = get(
        &fixture,
        &big_url,
        &[HeaderValue::from_static("bytes=0-10")],
    )
    .await;
    assert_eq!(answer.body, b"first line\n");

    // The worker's opening request; only its headers and first bytes are read here.
    for (asset, total, length) in [
        (big_url.clone(), big, big),
        (
            url(&fixture, large_text("huge.log")).await,
            huge,
            268_435_457,
        ),
    ] {
        let mut response = fixture
            .http
            .get(&asset)
            .header("range", "bytes=0-268435456")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 206);
        assert_eq!(
            response.headers()["content-range"],
            format!("bytes 0-{}/{total}", length - 1)
        );
        assert_eq!(response.headers()["content-length"], length.to_string());
        let first = response.chunk().await.unwrap().unwrap();
        assert!(!first.is_empty() && first[0] != 0);
        drop(response);
    }
    fixture.close().await;
}

/// `workspace-file` grants are confined to the workspace; `media-file` grants are host files under
/// the filesystem-read scope and, as `finalizeAbsoluteMediaFileAsset` resolves them, follow links
/// at minting only. Either way a range never reaches a file the grant did not name.
#[tokio::test]
async fn ranged_reads_stay_inside_the_workspace() {
    let fixture = Fixture::new().await;
    let outside = fixture.temp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("secret.png"), b"outside secret").unwrap();
    std::fs::write(fixture.root.join("inside.png"), b"0123456789").unwrap();
    std::os::unix::fs::symlink(outside.join("secret.png"), fixture.root.join("escape.png"))
        .unwrap();
    std::os::unix::fs::symlink(&outside, fixture.root.join("linked")).unwrap();
    let workspace_file = |path: &str| json!({"resource":{"_tag":"workspace-file","threadId":"thread-e","path":path}});
    // The control: a file inside the workspace mints and answers ranges.
    let inside = fixture
        .workspace
        .create_url(decode(workspace_file("inside.png")), now_ms())
        .await
        .unwrap();
    let inside = format!("{}{}", fixture.base, inside.relative_url.0);
    let answer = get(&fixture, &inside, &[HeaderValue::from_static("bytes=2-3")]).await;
    assert_eq!((answer.status, &answer.body[..]), (206, &b"23"[..]));
    let secret = outside.join("secret.png").to_string_lossy().into_owned();
    for path in [
        "escape.png",
        "linked/secret.png",
        "../outside/secret.png",
        "./../outside/secret.png",
        "linked/../linked/secret.png",
        secret.as_str(),
    ] {
        let minted = fixture
            .workspace
            .create_url(decode(workspace_file(path)), now_ms())
            .await;
        if let Ok(minted) = minted {
            let answer = get(
                &fixture,
                &format!("{}{}", fixture.base, minted.relative_url.0),
                &[HeaderValue::from_static("bytes=0-5")],
            )
            .await;
            panic!("{path} minted a URL that answered {}", answer.status);
        }
    }
    // The URL's name is checked against the grant; it cannot walk elsewhere.
    for tampered in [
        inside.replace("/inside.png", "/../outside/secret.png"),
        inside.replace("/inside.png", "/escape.png"),
        inside.replace("/inside.png", "/%2e%2e%2foutside%2fsecret.png"),
    ] {
        let response = fixture
            .http
            .get(&tampered)
            .header("range", "bytes=0-5")
            .send()
            .await
            .unwrap();
        assert_ne!(response.status(), 206, "{tampered}");
        let body = response.bytes().await.unwrap();
        assert!(!body.windows(6).any(|w| w == b"secret"), "{tampered}");
    }
    // A file swapped for a link after its URL was minted is not followed, ranged or not.
    std::fs::write(fixture.root.join("notes.txt"), b"0123456789").unwrap();
    for asset in [url(&fixture, large_text("notes.txt")).await, inside.clone()] {
        let name = if asset == inside {
            "inside.png"
        } else {
            "notes.txt"
        };
        std::fs::rename(
            fixture.root.join(name),
            fixture.root.join(format!("old-{name}")),
        )
        .unwrap();
        std::os::unix::fs::symlink(outside.join("secret.png"), fixture.root.join(name)).unwrap();
        for range in ["bytes=0-5", "bytes=-3"] {
            let response = fixture
                .http
                .get(&asset)
                .header("range", range)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 404, "{name} {range}");
            let body = response.bytes().await.unwrap();
            assert!(!body.windows(6).any(|w| w == b"secret"), "{name} {range}");
        }
    }
    fixture.close().await;
}

/// The large-text viewer reads one file through many ranges of one `media-file` URL. The URL
/// names the file's canonical path, and `resolveAsset` (apps/server/src/assets/AssetAccess.ts)
/// answers a request only while that path still resolves to itself. A file moved out of the
/// workspace on the same filesystem keeps its device, inode and single link, so a link planted
/// at its path, or at a folder above it, between two ranges must end the read.
#[tokio::test]
async fn a_read_ends_when_a_link_replaces_the_file_between_two_ranges() {
    let fixture = Fixture::new().await;
    let outside = fixture.temp.path().join("moved-out");
    std::fs::create_dir(&outside).unwrap();
    std::fs::create_dir(fixture.root.join("deep")).unwrap();
    for (name, moved) in [("swap.txt", "swap.txt"), ("deep/swap.txt", "deep")] {
        let file = fixture.root.join(name);
        std::fs::write(&file, b"PUBLIC_HEAD_SECRET_TAIL").unwrap();
        let asset = url(&fixture, large_text(&file.to_string_lossy())).await;
        let first = get(&fixture, &asset, &[HeaderValue::from_static("bytes=0-10")]).await;
        assert_eq!((first.status, &first.body[..]), (206, &b"PUBLIC_HEAD"[..]));
        let moved_from = fixture.root.join(moved);
        let moved_to = outside.join(name.replace('/', "-"));
        std::fs::rename(&moved_from, &moved_to).unwrap();
        std::os::unix::fs::symlink(&moved_to, &moved_from).unwrap();
        let second = fixture
            .http
            .get(&asset)
            .header("range", "bytes=11-22")
            .send()
            .await
            .unwrap();
        assert_eq!(second.status(), 404, "{name}");
        let body = second.bytes().await.unwrap();
        assert!(
            !body.windows(6).any(|w| w == b"SECRET"),
            "{name} served the moved file"
        );
    }
    fixture.close().await;
}

/// `streamMediaFile` (apps/server/src/assets/MediaFile.ts) refuses a read whose last byte,
/// `offset + length - 1`, is past `Number.MAX_SAFE_INTEGER`, so the byte at that index is still
/// served. `assetByteRange` already answers 416 for a range ending past it, which leaves the
/// whole-file read of a larger file as the only 413. The files are sparse; a filesystem that
/// cannot hold a file that large skips the check and says so.
#[tokio::test]
async fn a_read_may_end_on_the_byte_at_the_largest_safe_integer() {
    const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
    let fixture = Fixture::new().await;
    let mut assets = Vec::new();
    for size in [MAX_SAFE_INTEGER + 1, MAX_SAFE_INTEGER + 2] {
        let path = fixture.root.join(format!("huge-{size}.bin"));
        let mut file = std::fs::File::create(&path).unwrap();
        if let Err(error) = file.set_len(size) {
            assert_eq!(error.kind(), std::io::ErrorKind::FileTooLarge, "{error}");
            eprintln!("skipped: this filesystem cannot hold a sparse file of 2^53 bytes");
            fixture.close().await;
            return;
        }
        file.seek(SeekFrom::Start(MAX_SAFE_INTEGER)).unwrap();
        file.write_all(b"Z").unwrap();
        drop(file);
        assets.push(url(&fixture, large_text(&path.to_string_lossy())).await);
    }
    let last_safe = format!("bytes={MAX_SAFE_INTEGER}-{MAX_SAFE_INTEGER}");
    let answer = get(
        &fixture,
        &assets[0],
        &[HeaderValue::from_str(&last_safe).unwrap()],
    )
    .await;
    assert_eq!((answer.status, &answer.body[..]), (206, &b"Z"[..]));
    assert_eq!(
        answer.content_range,
        Some(format!(
            "bytes {MAX_SAFE_INTEGER}-{MAX_SAFE_INTEGER}/{}",
            MAX_SAFE_INTEGER + 1
        ))
    );
    // (asset, range, status): the whole of each file, and a range ending past the safe integer.
    for (asset, range, status) in [
        (&assets[0], None, 200),
        (&assets[1], None, 413),
        (&assets[1], Some(format!("bytes={MAX_SAFE_INTEGER}-")), 416),
    ] {
        let mut request = fixture.http.get(asset);
        if let Some(range) = &range {
            request = request.header("range", range);
        }
        // Only the status is read; the 200 would stream petabytes of zeros.
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), status, "{asset} {range:?}");
    }
    fixture.close().await;
}
