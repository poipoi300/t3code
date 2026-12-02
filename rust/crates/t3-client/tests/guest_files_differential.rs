//! `files_problem` against `guestFilesProblem` in the guest page's `guestStream.logic.ts`: the
//! same words for the same files, so a guest is told what the page of the owner's own server
//! would tell them.
#![cfg(not(target_arch = "wasm32"))]
#![allow(clippy::unwrap_used)]

use serde_json::{Value, json};
use std::{path::Path, process::Command};
use t3_client::guest::files::files_problem;

fn cases() -> Vec<Vec<(String, u64)>> {
    let mb = 1024 * 1024;
    let one = |kind: &str, size: u64| (kind.to_owned(), size);
    let mut all: Vec<Vec<(String, u64)>> = vec![vec![]];
    for kind in [
        "image/png",
        "IMAGE/PNG",
        "Image/Jpeg",
        "image/jpeg",
        "image/jpg",
        "image/gif",
        "image/webp",
        "image/WEBP",
        "image/svg+xml",
        "image/heic",
        "image/",
        "image",
        "IMAGE/",
        "application/pdf",
        "text/plain",
        "",
        "video/mp4",
        "application/octet-stream",
        " image/png",
        "image/png ",
    ] {
        for size in [0, 1, 10 * mb, 10 * mb + 1] {
            all.push(vec![one(kind, size)]);
        }
    }
    for count in 1..=6 {
        all.push((0..count).map(|_| one("image/png", 1)).collect());
        all.push((0..count).map(|_| one("text/plain", 10 * mb / 4)).collect());
        all.push(
            (0..count)
                .map(|_| one("text/plain", 10 * mb / 4 + 1))
                .collect(),
        );
        all.push((0..count).map(|_| one("image/svg+xml", 0)).collect());
    }
    // The first problem wins, in the page's order: count, then size, then type.
    all.push(vec![one("image/svg+xml", 10 * mb + 1)]);
    all.push((0..5).map(|_| one("image/svg+xml", 10 * mb)).collect());
    all.push(vec![
        one("image/png", 1),
        one("image/svg+xml", 1),
        one("text/plain", 0),
    ]);
    all.push(vec![
        one("text/plain", u64::from(u32::MAX)),
        one("text/plain", 1),
    ]);
    all
}

#[test]
fn the_files_problem_is_what_the_guest_page_says() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .unwrap();
    let cases = cases();
    let input = Value::Array(
        cases
            .iter()
            .map(|files| {
                Value::Array(
                    files
                        .iter()
                        .map(|(kind, size)| json!({"type": kind, "size": size}))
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
            import { guestFilesProblem } from "./apps/web/src/components/guest/guestStream.logic.ts";
            import { readFileSync } from "node:fs";
            const cases = JSON.parse(readFileSync(0, "utf8"));
            process.stdout.write(JSON.stringify(cases.map((files) => guestFilesProblem(files))));
            "#,
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            child.stdin.take().unwrap().write_all(input.to_string().as_bytes())?;
            child.wait_with_output()
        })
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(expected.len(), cases.len());
    for (index, (files, expected)) in cases.iter().zip(&expected).enumerate() {
        let actual = files_problem(files.iter().map(|(kind, size)| (kind.as_str(), *size)));
        assert_eq!(
            actual.map_or(Value::Null, Value::String),
            *expected,
            "case {index}: {files:?}"
        );
    }
}
