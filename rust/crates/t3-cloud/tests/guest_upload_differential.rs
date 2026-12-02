//! `classify_uploads` against `classifyGuestUploads` in `apps/server/src/guest/guestAttachments.ts`:
//! the same decision for the same files, on the names and types a guest controls.
#![cfg(not(target_arch = "wasm32"))]
#![allow(clippy::unwrap_used)]

use serde_json::{Value, json};
use std::{path::Path, process::Command};
use t3_cloud::{
    Error,
    guest::{GuestFailure, Upload, classify_uploads},
};

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\0";

struct Case {
    name: String,
    content_type: String,
    size: u64,
    header: Vec<u8>,
}

fn case(name: &str, content_type: &str, size: u64, header: &[u8]) -> Vec<Case> {
    vec![Case {
        name: name.into(),
        content_type: content_type.into(),
        size,
        header: header.into(),
    }]
}

/// Every case is a message: a list of files.
fn messages() -> Vec<Vec<Case>> {
    let mb = 1024 * 1024;
    let mut all = vec![
        case("a.png", "image/png", 5, PNG),
        case("a.png", " IMAGE/PNG; charset=x ", 5, PNG),
        case("a.png", "image/png", 5, b"<html>"),
        case("a.svg", "image/svg+xml", 5, b"<svg"),
        case("a.webp", "image/webp", 5, b"RIFF\0\0\0\0WEBP"),
        case("a.webp", "image/webp", 5, b"RIFF\0\0\0\0WEBX"),
        case("a.gif", "image/gif", 5, b"GIF89a"),
        case("a.jpg", "image/jpeg", 5, b"\xff\xd8\xff\xe0"),
        case("a.jpg", "image/jpg", 5, b"\xff\xd8\xff\xe0"),
        case("a.heic", "image/heic", 5, b"ftypheic"),
        case("a.txt", "text/plain", 0, b""),
        case("a.txt", "", 3, b""),
        case("a.txt", ";charset=utf-8", 3, b""),
        case("a.bin", "application/octet-stream", 3, b""),
        // Types: the case changes with Unicode rules, the length is UTF-16 units.
        case("a.txt", "TEXT/İ", 3, b""),
        case("a.txt", "text/ΑΣ", 3, b""),
        case("a.txt", &format!("text/{}", "x".repeat(95)), 3, b""),
        case("a.txt", &format!("text/{}", "x".repeat(96)), 3, b""),
        case("a.txt", &format!("text/{}", "😀".repeat(47)), 3, b""),
        case("a.txt", &format!("text/{}", "😀".repeat(48)), 3, b""),
        case("a.txt", &format!("text/{}", "é".repeat(96)), 3, b""),
        // Names: separators, controls, direction overrides, trimming and the length cap.
        case("", "text/plain", 3, b""),
        case("   ", "text/plain", 3, b""),
        case("", "image/png", 5, PNG),
        case("\u{feff}a\u{feff}", "text/plain", 3, b""),
        case("\u{a0}\u{2003}a b\u{3000}", "text/plain", 3, b""),
        case("\u{85}a\u{85}", "text/plain", 3, b""),
        case("a\u{2028}b\u{2029}", "text/plain", 3, b""),
        case("../../etc/passwd", "text/plain", 3, b""),
        case("..\\..\\evil.exe", "text/plain", 3, b""),
        case("/abs/path.txt", "text/plain", 3, b""),
        case("C:\\Windows\\a.txt", "text/plain", 3, b""),
        case("a\0b\u{1}c\u{7f}.txt", "text/plain", 3, b""),
        case("invoice\u{202e}fdp.exe", "text/plain", 3, b""),
        case(
            "\u{61c}\u{200e}\u{200f}\u{2066}\u{2069}x",
            "text/plain",
            3,
            b"",
        ),
        case(&"n".repeat(255), "text/plain", 3, b""),
        case(&"n".repeat(256), "text/plain", 3, b""),
        case(&format!("{}😀", "n".repeat(253)), "text/plain", 3, b""),
        case(&"😀".repeat(100), "text/plain", 3, b""),
        case(&" ".repeat(10), "text/plain", 3, b""),
        case(&format!("{}x", " ".repeat(300)), "text/plain", 3, b""),
        // Sizes: the total is checked before each file.
        case("a.bin", "text/plain", 10 * mb, b""),
        case("a.bin", "text/plain", 10 * mb + 1, b""),
        case("a.bin", "image/png", 10 * mb + 1, PNG),
    ];
    let files = |n: usize, size: u64| -> Vec<Case> {
        (0..n)
            .map(|i| Case {
                name: format!("f{i}.txt"),
                content_type: "text/plain".into(),
                size,
                header: Vec::new(),
            })
            .collect()
    };
    all.extend([
        files(4, 1),
        files(5, 1),
        files(4, 10 * mb / 4),
        files(4, 10 * mb / 4 + 1),
        files(5, 0),
        files(6, 10 * mb),
    ]);
    // A bad file anywhere, and an earlier file that is fine.
    let mut mixed = files(2, 5);
    mixed.extend(case("x.png", "image/png", 5, b"<html>"));
    all.push(mixed);
    let mut mixed = case("x.png", "image/png", 5, PNG);
    mixed.extend(files(1, 0));
    all.push(mixed);
    all
}

fn typescript(messages: &[Vec<Case>]) -> Vec<Value> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .unwrap();
    let input = Value::Array(
        messages
            .iter()
            .map(|files| {
                Value::Array(
                    files
                        .iter()
                        .map(|file| {
                            json!({"name": file.name, "contentType": file.content_type,
                                "sizeBytes": file.size, "header": file.header})
                        })
                        .collect(),
                )
            })
            .collect(),
    );
    let output = Command::new("node")
        .current_dir(root)
        .args([
            "--input-type=module",
            "-e",
            r#"
            import { classifyGuestUploads } from "./apps/server/src/guest/guestAttachments.ts";
            import { readFileSync } from "node:fs";
            const messages = JSON.parse(readFileSync(0, "utf8"));
            const decided = messages.map((files) =>
              classifyGuestUploads(files.map((file) => ({ ...file, header: Uint8Array.from(file.header) }))));
            process.stdout.write(JSON.stringify(decided));
            "#,
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.to_string().as_bytes())?;
            child.wait_with_output()
        })
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn rust(files: &[Case]) -> Value {
    let uploads = files
        .iter()
        .map(|file| Upload {
            name: &file.name,
            content_type: &file.content_type,
            size: file.size,
            header: &file.header,
        })
        .collect::<Vec<_>>();
    match classify_uploads(&uploads) {
        Ok(drafts) => json!({
            "ok": true,
            "attachments": drafts.iter().map(|draft| json!({
                "type": if draft.image { "image" } else { "file" },
                "name": draft.name, "mimeType": draft.mime_type, "sizeBytes": draft.size,
            })).collect::<Vec<_>>(),
        }),
        Err(Error::Guest(failure)) => json!({"ok": false, "reason": match failure {
            GuestFailure::TooManyFiles => "too_many_files",
            GuestFailure::TooLarge => "too_large",
            GuestFailure::UnsupportedFile => "unsupported_file",
            other => panic!("{other:?}"),
        }}),
        Err(other) => panic!("{other:?}"),
    }
}

#[test]
fn upload_classification_matches_typescript() {
    let messages = messages();
    let expected = typescript(&messages);
    assert_eq!(expected.len(), messages.len());
    for (index, (files, expected)) in messages.iter().zip(&expected).enumerate() {
        let names: Vec<_> = files.iter().map(|f| (&f.name, &f.content_type)).collect();
        assert_eq!(&rust(files), expected, "case {index}: {names:?}");
    }
}
