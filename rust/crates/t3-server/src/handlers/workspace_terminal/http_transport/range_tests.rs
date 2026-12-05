//! `byte_range` against `assetByteRange` itself: the function is cut from
//! apps/server/src/http.ts and run by Node on the same headers and sizes, hand-picked and
//! generated. Headers are bytes here and latin1 strings to Node, as Node decodes them.
#![allow(clippy::unwrap_used)]

use super::{ByteRange, byte_range, single_header};
use axum::http::{HeaderMap, HeaderValue};
use serde_json::{Value, json};
use std::{io::Write, process::Command};

const SIZES: [u64; 14] = [
    0,
    1,
    2,
    10,
    255,
    1 << 20,
    (1 << 20) + 1,
    150_000_000,
    300_000_000,
    9_007_199_254_740_991,
    9_007_199_254_740_992,
    9_007_199_254_740_993,
    1 << 62,
    u64::MAX,
];

const NUMBERS: [&str; 18] = [
    "",
    "0",
    "00",
    "1",
    "2",
    "9",
    "10",
    "007",
    "255",
    "1048576",
    "149999999",
    "268435456",
    "9007199254740991",
    "9007199254740992",
    "18446744073709551615",
    "18446744073709551616",
    "340282366920938463463374607431768211456",
    "99999999999999999999999999999999999999999999999999",
];

const JUNK: [&[u8]; 14] = [
    b" ",
    b"\t",
    b"\xa0",
    b"\xc2\xa0",
    b",",
    b";",
    b"+",
    b"x",
    b"-",
    b"=",
    b"\x0b",
    b"\r",
    b"\n",
    b"\xd9\xa0",
];

const PREFIXES: [&[u8]; 9] = [
    b"bytes=", b"BYTES=", b"ByTeS=", b"bytes =", b"byte=", b"bytes", b"items=", b"", b"bytes:",
];

/// xorshift64*: the cases are the same on every run.
struct Random(u64);
impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[(self.next() % items.len() as u64) as usize]
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

fn hand_picked() -> Vec<Vec<u8>> {
    [
        &b"bytes=0-0"[..],
        b"bytes=2-5",
        b"bytes=-3",
        b"bytes=8-",
        b"bytes=-0",
        b"bytes=-000",
        b"bytes=0-",
        b"bytes=-",
        b"bytes=",
        b"bytes=3-2",
        b"bytes=0-1,2-3",
        b"bytes=0-1, bytes=2-3",
        b" bytes=0-1 ",
        b"\tbytes=0-1\t",
        b"\xa0bytes=0-1\xa0",
        b"\xa0\xa0 \t",
        b"bytes=0\xa0-1",
        b"bytes=0-1\xc2\xa0",
        b"bytes=\xd9\xa0-1",
        b"bytes = 0-1",
        b"bytes=1--2",
        b"bytes=--1",
        b"bytes=+1-2",
        b"bytes=1-+2",
        b"bytes=0x1-2",
        b"bytes=1e3-",
        b"bytes=0-268435456",
        b"bytes=18446744073709551616-",
        b"bytes=-18446744073709551616",
        b"bytes=9007199254740991-",
        b"bytes=9007199254740992-",
        b"bytes=0-9007199254740992",
        b"bytes=00000000000000000000000000000000000000000000000000002-3",
        b"bytes=99999999999999999999999999999999999999999999-88888888888888888888888888888888888888888",
        b"bytes=88888888888888888888888888888888888888888-99999999999999999999999999999999999999999999",
        b"",
        b"\x0b",
    ]
    .into_iter()
    .map(<[u8]>::to_vec)
    .collect()
}

fn generated(random: &mut Random, count: usize) -> Vec<Vec<u8>> {
    (0..count)
        .map(|_| {
            let mut header = Vec::new();
            if random.chance(15) {
                header.extend_from_slice(random.pick(&JUNK));
            }
            header.extend_from_slice(random.pick(&PREFIXES));
            if random.chance(10) {
                header.extend_from_slice(random.pick(&JUNK));
            }
            header.extend_from_slice(random.pick(&NUMBERS).as_bytes());
            if random.chance(90) {
                header.push(b'-');
            }
            header.extend_from_slice(random.pick(&NUMBERS).as_bytes());
            if random.chance(15) {
                header.extend_from_slice(random.pick(&JUNK));
                if random.chance(50) {
                    header.extend_from_slice(random.pick(&NUMBERS).as_bytes());
                }
            }
            if random.chance(5) {
                header = (0..random.next() % 12)
                    .map(|_| random.pick(b"bytes=-0123456789, \t\xa0"))
                    .collect();
            }
            header
        })
        .collect()
}

fn encode(range: Option<ByteRange>) -> Value {
    match range {
        None => Value::Null,
        Some(ByteRange::Unsatisfiable) => json!("unsatisfiable"),
        Some(ByteRange::Range { start, end }) => json!([start.to_string(), end.to_string()]),
    }
}

/// `assetByteRange` as the server runs it, on each `[latin1 header, size]`.
fn typescript(cases: &[(Vec<u8>, u64)]) -> Vec<Value> {
    let source = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../apps/server/src/http.ts"
    ))
    .unwrap();
    let start = source.find("\nfunction assetByteRange(").unwrap() + 1;
    let end = start + source[start..].find("\n}\n").unwrap() + 2;
    let script = format!(
        "{}\nconst cases = JSON.parse(require('node:fs').readFileSync(0, 'utf8'));\n\
         console.log(JSON.stringify(cases.map(([header, size]) => {{\n\
           const range = assetByteRange(header, BigInt(size));\n\
           return range === null ? null : range._tag === 'Unsatisfiable' ? 'unsatisfiable'\n\
             : [range.offset.toString(), (range.offset + range.bytesToRead - 1n).toString()];\n\
         }})));",
        &source[start..end]
    );
    let input = Value::Array(
        cases
            .iter()
            .map(|(header, size)| {
                let latin1: String = header.iter().map(|&byte| char::from(byte)).collect();
                json!([latin1, size.to_string()])
            })
            .collect(),
    );
    let mut node = Command::new("node")
        .args(["--input-type=commonjs-typescript", "-e", &script])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("node runs the TypeScript reference");
    node.stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let output = node.wait_with_output().unwrap();
    assert!(output.status.success(), "node failed");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn byte_range_matches_the_typescript_asset_byte_range() {
    let mut random = Random(0x5eed_1234_abcd_ef01);
    let headers: Vec<Vec<u8>> = hand_picked()
        .into_iter()
        .chain(generated(&mut random, 4000))
        .collect();
    let mut cases = Vec::new();
    for header in &headers {
        for size in SIZES {
            cases.push((header.clone(), size));
        }
        cases.push((header.clone(), random.next() % 1_000_000));
    }
    let expected = typescript(&cases);
    assert_eq!(expected.len(), cases.len());
    let mut kinds = [0_usize; 3];
    for ((header, size), expected) in cases.iter().zip(expected) {
        let actual = encode(byte_range(header, *size));
        assert_eq!(
            actual,
            expected,
            "header {:?} size {size}",
            header.escape_ascii().to_string()
        );
        kinds[match actual {
            Value::Null => 0,
            Value::String(_) => 1,
            _ => 2,
        }] += 1;
    }
    // Every outcome is exercised, so agreement is not agreement on "ignore".
    assert!(kinds.iter().all(|&count| count > 500), "{kinds:?}");
}

#[test]
fn a_repeated_range_header_is_no_range() {
    let mut headers = HeaderMap::new();
    assert!(single_header(&headers, "range").is_none());
    headers.append("range", HeaderValue::from_static("bytes=0-1"));
    assert_eq!(
        single_header(&headers, "range").map(HeaderValue::as_bytes),
        Some(&b"bytes=0-1"[..])
    );
    headers.append("range", HeaderValue::from_static("bytes=0-1"));
    assert!(single_header(&headers, "range").is_none());
}

/// The body is the range and nothing past it, even when the file is longer: the response never
/// reads further than its `Content-Length`, which HTTP framing alone would hide from a client.
#[tokio::test]
async fn a_range_answer_holds_its_bytes_and_no_more() {
    use axum::http::Method;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.log");
    std::fs::write(&path, vec![b'a'; 3 * 1024 * 1024]).unwrap();
    let path = t3_workspace::paths::canonicalize(path).unwrap();
    for (range, length) in [
        ("bytes=0-0", 1),
        ("bytes=1048576-2097151", 1_048_576),
        ("bytes=-5", 5),
    ] {
        let file = t3_workspace::assets::OpenMediaFile::open(&path, None)
            .unwrap()
            .unwrap();
        let asset = super::ResolvedAsset::File {
            path: path.clone(),
            download: true,
            file_name: None,
            mime_type: None,
            file,
            render_intent: None,
        };
        let mut headers = HeaderMap::new();
        headers.insert("range", HeaderValue::from_static(range));
        let response = super::asset_response(asset, &Method::GET, &headers)
            .await
            .unwrap();
        assert_eq!(response.status(), 206, "{range}");
        assert_eq!(response.headers()["content-length"], length.to_string());
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.len(), length, "{range}");
    }
}
