//! How a multipart part says what it is: `part_headers` against the TypeScript server's parser
//! (`parseDisposition` and `parse` of `contentType.ts`, in the `effect` build the server runs),
//! on the filenames and types a guest controls.
#![cfg(not(target_arch = "wasm32"))]
#![allow(clippy::unwrap_used)]

use serde_json::{Value, json};
use std::{path::Path, process::Command};
use t3_cloud::guest::{parse_disposition, part_content_type};

fn dispositions() -> Vec<String> {
    let mut all: Vec<String> = [
        r#"form-data; name="file"; filename="a.txt""#,
        r#"form-data; name="file""#,
        r#"form-data; filename="a.txt""#,
        r#"form-data"#,
        r#"attachment; filename=plain.txt"#,
        r#"FORM-DATA; NAME="file"; FileName="Mixed.TXT""#,
        r#"form-data;name="file";filename="tight.txt""#,
        "form-data;\t name = \"file\" ;\tfilename\t=\t\"tab.txt\"\t",
        r#"form-data; name="file"; filename="""#,
        // Quoted pairs are kept as they are written.
        r#"form-data; name="file"; filename="a\"b.txt""#,
        r#"form-data; name="file"; filename="a\\b.txt""#,
        r#"form-data; name="file"; filename="C:\dir\a.txt""#,
        // A name that ends in a backslash never closes its quote: the header is malformed.
        r#"form-data; name="file"; filename="trail\""#,
        r#"form-data; name="file"; filename="C:\logs\\""#,
        r#"form-data; name="file"; filename="C:\logs\\\""#,
        // RFC 8187.
        r#"form-data; name="file"; filename*=UTF-8''r%C3%A9sum%C3%A9.txt"#,
        r#"form-data; name="file"; filename*=utf-8'en'a%20b.txt"#,
        r#"form-data; name="file"; filename*=ISO-8859-1''caf%E9.txt"#,
        r#"form-data; name="file"; filename*=UTF-8''%FF.txt"#,
        r#"form-data; name="file"; filename*=UTF-8''%E0%A4%A"#,
        r#"form-data; name="file"; filename*=KOI8-R''x"#,
        r#"form-data; name="file"; filename*=UTF-8''a b"#,
        r#"form-data; name="file"; filename="plain.txt"; filename*=UTF-8''star.txt"#,
        r#"form-data; name="file"; filename*=UTF-8''star.txt; filename="plain.txt""#,
        r#"form-data; name="file"; filename*="UTF-8''quoted.txt""#,
        // Repeats, junk and the shapes of other parsers.
        r#"form-data; name="a"; name="b""#,
        r#"form-data; name="file"; filename="a.txt"; filename="b.txt""#,
        r#"form-data; name="file"; filename="a.txt"; "#,
        r#"form-data; name="file"; filename="a.txt";"#,
        r#"form-data; name="file"; filename=a b"#,
        r#"form-data; name="file" filename="a.txt""#,
        r#"form-data; name="file"; filename='a.txt'"#,
        r#"form-data; name=file; filename=a.txt"#,
        r#"form-data; name="fi le"; filename="a b.txt""#,
        r#"form-data; name="file"; filename="a.txt"x"#,
        r#"form-data; name="file"; =x"#,
        r#"; name="file""#,
        r#""#,
        r#"   "#,
        r#"form data; name="file""#,
        r#"form-data;; name="file""#,
        // Characters a quoted string takes, and ones it does not.
        "form-data; name=\"file\"; filename=\"日本語.txt\"",
        "form-data; name=\"file\"; filename=\"emoji 😀.txt\"",
        "form-data; name=\"file\"; filename=\"nul\u{0}.txt\"",
        "form-data; name=\"file\"; filename=\"one\u{1}.txt\"",
        "form-data; name=\"file\"; filename=\"bell\u{7}.txt\"",
        "form-data; name=\"file\"; filename=\"del\u{7f}.txt\"",
        "form-data; name=\"file\"; filename=\"tab\there.txt\"",
        "form-data; name=\"file\"; filename=\"nel\u{85}.txt\"",
        "form-data; name=\"file\"; filename=\"bidi\u{202e}fdp.exe\"",
        "form-data; name=\"file\"; filename=\"a\\\u{1}b\"",
        "form-data; name=\"file\"; filename=\"a\\\tb\"",
        "form-data; name=\"file\"; filename=\"a\\\u{7f}b\"",
        "\u{a0}form-data; name=\"file\"\u{a0}",
        "form-data\u{a0}; name=\"file\"",
        "form-data; name=\"file\"; filename=\"..\\..\\evil.exe\"",
        "form-data; name=\"file\"; filename=\"../../etc/passwd\"",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    all.push(format!(
        "form-data; name=\"file\"; filename=\"{}\"",
        "n".repeat(300)
    ));
    all
}

fn content_types() -> Vec<String> {
    [
        "text/plain",
        "TEXT/Plain",
        "  text/plain  ",
        "image/png",
        "image/png ; charset=utf-8",
        "image/png;charset=utf-8",
        "image/png;  charset=utf-8",
        "image/png; charset=\"utf-8\"",
        "image/png; charset=\"a\\\"b\"",
        "image/png; badparam",
        "image/png; a=b; c",
        "image/png; a=b;",
        "image/png;",
        "image/png ;",
        "image/svg+xml ; charset=utf-8",
        "image/svg+xml",
        "application/octet-stream",
        "application/octet-stream; x=y",
        "application/x-www-form-urlencoded",
        "text/html; charset=\"x",
        "text/",
        "/plain",
        "text",
        "text/plain/extra",
        "te xt/plain",
        "text/pla`in",
        "text/pla{in",
        "text/plain\t; a=b",
        "text/plain; a=b\t",
        "text/plain; a=b ",
        "text/plain; a=b  ; c=d",
        "text/plain ;a=b",
        "text/\u{0130}",
        "TEXT/\u{0391}\u{03a3}",
        "",
        "   ",
        ";",
        "; charset=x",
        "multipart/form-data; boundary=x",
        "image/jpeg",
        "image/jpg",
        "image/gif; q=1",
        "image/webp",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

fn typescript(dispositions: &[String], types: &[String]) -> Value {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .unwrap();
    let input = json!({"dispositions": dispositions, "types": types});
    let output = Command::new("node")
        .current_dir(root)
        .args([
            "--input-type=module",
            "-e",
            r#"
            import * as CT from "./apps/server/node_modules/effect/dist/http/MultipartParser/internal/contentType.js";
            import { readFileSync } from "node:fs";
            const input = JSON.parse(readFileSync(0, "utf8"));
            const dispositions = input.dispositions.map((header) => {
              const parsed = CT.parseDisposition(header);
              return parsed === undefined ? null : {
                kind: parsed.value,
                name: parsed.parameters.name ?? null,
                filename: parsed.filename ?? null,
              };
            });
            // What the parser makes of a part's type, with and without a filename.
            const types = input.types.map((header) => {
              const parsed = CT.parse(header);
              return [true, false].map((named) =>
                parsed.value === "" ? (named ? "application/octet-stream" : "text/plain") : parsed.value);
            });
            process.stdout.write(JSON.stringify({ dispositions, types }));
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

#[test]
fn a_parts_disposition_and_type_are_read_as_the_typescript_server_reads_them() {
    let (dispositions, types) = (dispositions(), content_types());
    let expected = typescript(&dispositions, &types);
    for (header, expected) in dispositions
        .iter()
        .zip(expected["dispositions"].as_array().unwrap())
    {
        let rust = parse_disposition(header).map_or(
            Value::Null,
            |parsed| json!({"kind": parsed.kind, "name": parsed.name, "filename": parsed.filename}),
        );
        assert_eq!(&rust, expected, "disposition {header:?}");
    }
    for (header, expected) in types.iter().zip(expected["types"].as_array().unwrap()) {
        for (named, expected) in [true, false].into_iter().zip(expected.as_array().unwrap()) {
            assert_eq!(
                part_content_type(Some(header), named),
                expected.as_str().unwrap(),
                "type {header:?} named={named}"
            );
        }
    }
    // No header at all.
    assert_eq!(part_content_type(None, true), "application/octet-stream");
    assert_eq!(part_content_type(None, false), "text/plain");
}
