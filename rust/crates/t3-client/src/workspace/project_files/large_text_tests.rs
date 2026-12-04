#![allow(clippy::unwrap_used)]

use super::*;
use futures::executor::block_on;
use std::cell::RefCell;

/// The ranges a fetch was asked for, first and last byte.
type Asked = Rc<RefCell<Vec<(u64, u64)>>>;

/// A fetch over `bytes` that records each range asked for.
fn served(bytes: Rc<Vec<u8>>) -> (RangeFetch, Asked) {
    let asked = Rc::new(RefCell::new(Vec::new()));
    let log = asked.clone();
    let fetch: RangeFetch = Rc::new(move |start, end| {
        log.borrow_mut().push((start, end));
        ready(Ok(serve_range(&bytes, "W/\"v1\"", start, end))).boxed_local()
    });
    (fetch, asked)
}

fn loaded(bytes: &[u8], delimiter: Option<char>) -> LargeText {
    let text = LargeText::new(delimiter);
    let (fetch, _) = served(Rc::new(bytes.to_vec()));
    block_on(text.load(fetch));
    text
}

fn lines(page: Vec<Vec<String>>) -> Vec<String> {
    page.into_iter().map(|mut row| row.remove(0)).collect()
}

#[test]
fn lines_split_on_lf_crlf_and_cr_and_the_last_line_needs_no_newline() {
    let text = loaded(b"one\r\ntwo\rthree\nfour", None);
    let view = text.view();
    assert_eq!(view.error, None);
    assert_eq!(
        view.meta,
        Some(Meta {
            count: 4,
            columns: 1,
            complete: true,
            size_bytes: 19
        })
    );
    assert_eq!(
        lines(text.page(0).unwrap().unwrap()),
        ["one", "two", "three", "four"]
    );
    assert!(text.page(1).is_none(), "no rows past the last");
    let text = loaded(b"\n\n", None);
    assert_eq!(text.view().meta.unwrap().count, 2);
    assert_eq!(lines(text.page(0).unwrap().unwrap()), ["", ""]);
}

#[test]
fn a_byte_order_mark_is_not_counted_or_shown_and_copies_without_it() {
    let text = loaded("\u{feff}first\nsecond\n".as_bytes(), None);
    assert_eq!(text.view().meta.unwrap().count, 2);
    assert_eq!(lines(text.page(0).unwrap().unwrap()), ["first", "second"]);
    assert_eq!(block_on(text.copy()).unwrap(), "first\nsecond\n");
}

#[test]
fn an_empty_file_is_complete_with_no_rows() {
    let text = loaded(b"", None);
    assert_eq!(
        text.view().meta,
        Some(Meta {
            count: 0,
            columns: 1,
            complete: true,
            size_bytes: 0
        })
    );
    assert!(text.page(0).is_none());
}

/// `count` lines of `width` bytes each: `line 0000042 xxxx…\n`.
fn numbered(count: usize, width: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(count * width);
    for line in 0..count {
        let start = bytes.len();
        bytes.extend_from_slice(format!("line {line:07} ").as_bytes());
        bytes.resize(start + width - 1, b'x');
        bytes.push(b'\n');
    }
    bytes
}

#[test]
fn a_file_past_one_megabyte_is_read_in_ranges_and_paged_to_its_end() {
    let bytes = Rc::new(numbered(30_000, 64)); // 1.92 MB
    let text = LargeText::new(None);
    let (fetch, asked) = served(bytes.clone());
    block_on(text.load(fetch));
    let meta = text.view().meta.unwrap();
    assert_eq!((meta.count, meta.complete), (30_000, true));
    assert_eq!(meta.size_bytes, bytes.len() as u64);
    let asked = asked.borrow();
    assert_eq!(
        asked[0],
        (0, FIRST_SCREEN_BYTES - 1),
        "the first screen first"
    );
    assert_eq!(
        asked[1],
        (
            FIRST_SCREEN_BYTES,
            FIRST_SCREEN_BYTES + RANGE_CHUNK_BYTES - 1
        )
    );
    assert_eq!(asked.len(), 2);
    let last = lines(text.page(29_999 / PREVIEW_PAGE_ROWS).unwrap().unwrap());
    assert!(last.last().unwrap().starts_with("line 0029999 "));
    // A row that straddles the first screen's end reads whole from both ranges.
    let straddle = FIRST_SCREEN_BYTES as usize / 64;
    let page = lines(text.page(straddle / PREVIEW_PAGE_ROWS).unwrap().unwrap());
    let row = &page[straddle % PREVIEW_PAGE_ROWS];
    assert!(row.starts_with(&format!("line {straddle:07} ")) && row.len() == 63);
}

#[test]
fn the_first_screen_is_drawn_before_the_rest_is_indexed() {
    let bytes = Rc::new(numbered(1_000, 64));
    let text = LargeText::new(None);
    let gate = Rc::new(RefCell::new(None::<futures::channel::oneshot::Sender<()>>));
    let release = gate.clone();
    let fetch: RangeFetch = Rc::new(move |start, end| {
        let response = serve_range(&bytes, "v", start, end);
        if start == 0 {
            return ready(Ok(response)).boxed_local();
        }
        let (send, wait) = futures::channel::oneshot::channel();
        *release.borrow_mut() = Some(send);
        async move {
            wait.await.ok();
            Ok(response)
        }
        .boxed_local()
    });
    let mut load = text.load(fetch);
    block_on(async {
        assert!(futures::poll!(&mut load).is_pending());
    });
    let meta = text.view().meta.unwrap();
    assert!(!meta.complete, "Indexing…");
    assert_eq!(meta.count, FIRST_SCREEN_BYTES as usize / 64);
    assert_eq!(
        lines(text.page(0).unwrap().unwrap())[0],
        format!("line {:07} {}", 0, "x".repeat(50))
    );
    assert_eq!(
        block_on(text.copy()),
        Err(messages::WAIT_FOR_LOAD.to_owned())
    );
    gate.borrow_mut().take().unwrap().send(()).unwrap();
    block_on(load);
    assert_eq!(text.view().meta.unwrap().count, 1_000);
    assert!(text.view().meta.unwrap().complete);
}

#[test]
fn a_file_past_one_hundred_megabytes_pages_with_bounded_offsets() {
    let rows = 1_100_000;
    let bytes = Rc::new(numbered(rows, 100)); // 110 MB
    let text = LargeText::new(None);
    let (fetch, asked) = served(bytes.clone());
    block_on(text.load(fetch));
    let view = text.view();
    assert_eq!(view.error, None);
    assert_eq!(view.meta.unwrap().count, rows);
    let (retained, pages) = text.retained();
    assert_eq!(retained, bytes.len() as u64);
    assert_eq!(
        pages,
        (rows + 1).div_ceil(OFFSET_PAGE_ENTRIES),
        "65,536 offsets a page"
    );
    assert!(asked.borrow().len() > 25, "ranges of at most 4 MB");
    assert!(
        asked
            .borrow()
            .iter()
            .all(|(s, e)| e - s < RANGE_CHUNK_BYTES)
    );
    let page = lines(text.page((rows - 1) / PREVIEW_PAGE_ROWS).unwrap().unwrap());
    assert!(page.last().unwrap().starts_with("line 1099999 "));
    let middle = lines(text.page(600_000 / PREVIEW_PAGE_ROWS).unwrap().unwrap());
    assert!(middle[0].starts_with("line 0600000 "));
}

#[test]
fn files_past_256_megabytes_are_refused_from_the_first_range() {
    let text = LargeText::new(None);
    let asked = Rc::new(Cell::new(0));
    let count = asked.clone();
    let fetch: RangeFetch = Rc::new(move |start, end| {
        count.set(count.get() + 1);
        let total = LARGE_TEXT_MAX_BYTES + 1;
        ready(Ok(range_response(
            206,
            &[("Content-Range", format!("bytes {start}-{end}/{total}"))],
            vec![b'a'; (end - start + 1) as usize],
        )))
        .boxed_local()
    });
    block_on(text.load(fetch));
    assert_eq!(text.view().error.as_deref(), Some(messages::TOO_LARGE));
    assert_eq!(asked.get(), 1);
    assert_eq!(text.retained().0, 0);
}

#[test]
fn binary_long_records_and_too_many_rows_stop_the_index() {
    let text = loaded(b"text\nwith\0zero\n", None);
    assert_eq!(text.view().error.as_deref(), Some(messages::BINARY));
    // The worker refuses a byte more than 1 MB past its row's start: 1 MB + 2 bytes.
    let mut long = b"short\n".to_vec();
    long.extend(std::iter::repeat_n(b'a', 1024 * 1024 + 2));
    let text = loaded(&long, None);
    assert_eq!(
        text.view().error.as_deref(),
        Some(messages::RECORD_TOO_LONG)
    );
    let mut exactly = b"short\n".to_vec();
    exactly.extend(std::iter::repeat_n(b'a', 1024 * 1024 + 1));
    assert_eq!(loaded(&exactly, None).view().error, None);
    let text = loaded(&vec![b'\n'; LARGE_TEXT_MAX_ROWS], None);
    assert_eq!(text.view().meta.unwrap().count, LARGE_TEXT_MAX_ROWS);
    assert_eq!(
        text.retained().1,
        (LARGE_TEXT_MAX_ROWS + 1).div_ceil(OFFSET_PAGE_ENTRIES)
    );
    let text = loaded(&vec![b'\n'; LARGE_TEXT_MAX_ROWS + 1], None);
    assert_eq!(text.view().error.as_deref(), Some(messages::TOO_MANY_ROWS));
    let mut unterminated = vec![b'\n'; LARGE_TEXT_MAX_ROWS];
    unterminated.push(b'z');
    let text = loaded(&unterminated, None);
    assert_eq!(text.view().error.as_deref(), Some(messages::TOO_MANY_ROWS));
}

/// The second range comes from a different file: another total, validator, start or length.
#[test]
fn a_file_that_changes_between_ranges_is_an_incomplete_download() {
    let original = Rc::new(numbered(1_000, 64));
    type Tamper = fn(&mut HttpResponse);
    let cases: [(&str, Tamper); 6] = [
        ("total", |r| {
            r.headers
                .insert("content-range".into(), "bytes 16384-63999/64001".into());
        }),
        ("validator", |r| {
            r.headers.insert("etag".into(), "W/\"v2\"".into());
        }),
        ("no validator", |r| {
            r.headers.remove("etag");
        }),
        ("start", |r| {
            r.headers
                .insert("content-range".into(), "bytes 16385-63999/64000".into());
        }),
        ("length", |r| {
            r.body.push(b'x');
        }),
        ("status", |r| r.status = 200),
    ];
    for (name, tamper) in cases {
        let bytes = original.clone();
        let text = LargeText::new(None);
        let fetch: RangeFetch = Rc::new(move |start, end| {
            let mut response = serve_range(&bytes, "W/\"v1\"", start, end);
            if start > 0 {
                tamper(&mut response);
            }
            ready(Ok(response)).boxed_local()
        });
        block_on(text.load(fetch));
        assert_eq!(
            text.view().error.as_deref(),
            Some(messages::INCOMPLETE),
            "{name}"
        );
    }
}

#[test]
fn failed_and_malformed_answers_name_the_worker_errors() {
    let refuse: RangeFetch = Rc::new(|_, _| ready(Err(AssetReadError::Unavailable)).boxed_local());
    let text = LargeText::new(None);
    block_on(text.load(refuse));
    assert_eq!(text.view().error.as_deref(), Some(messages::LOAD_FAILED));
    for (status, range) in [
        (404, None),
        (416, Some("bytes */10")),
        (206, None),
        (206, Some("bytes 0-3/2")),
        (206, Some("bytes 0-3")),
        (206, Some("bytes  0-3/10")),
        (206, Some("bytes +0-3/10")),
        (206, Some("items 0-3/10")),
    ] {
        let text = LargeText::new(None);
        let fetch: RangeFetch = Rc::new(move |_, _| {
            let headers: Vec<(&str, String)> = range
                .map(|r| ("content-range", r.to_owned()))
                .into_iter()
                .collect();
            ready(Ok(range_response(status, &headers, b"abcd".to_vec()))).boxed_local()
        });
        block_on(text.load(fetch));
        assert_eq!(
            text.view().error.as_deref(),
            Some(messages::LOAD_FAILED),
            "{status} {range:?}"
        );
    }
    // A server that ignores Range answers 200 with the whole file.
    let text = LargeText::new(None);
    let fetch: RangeFetch = Rc::new(|_, _| {
        ready(Ok(range_response(
            200,
            &[("content-length", "6".into())],
            b"a\nb\nc\n".to_vec(),
        )))
        .boxed_local()
    });
    block_on(text.load(fetch));
    assert_eq!(text.view().meta.unwrap().count, 3);
}

#[test]
fn tables_keep_quoted_newlines_in_one_record_and_count_columns() {
    let csv = b"name,note,qty\n\"Widget\",\"two\nlines, quoted\",3\nBolt,\"say \"\"hi\"\"\",10\n";
    let text = loaded(csv, Some(','));
    let meta = text.view().meta.unwrap();
    assert_eq!((meta.count, meta.columns), (3, 3));
    let rows = text.page(0).unwrap().unwrap();
    assert_eq!(rows[1], ["Widget", "two\nlines, quoted", "3"]);
    assert_eq!(rows[2], ["Bolt", "say \"hi\"", "10"]);
    let wide: String = (0..1500)
        .map(|i| format!("c{i}"))
        .collect::<Vec<_>>()
        .join("\t");
    let text = loaded(format!("{wide}\n1\t2\n").as_bytes(), Some('\t'));
    let meta = text.view().meta.unwrap();
    assert_eq!(
        meta.columns, LARGE_TEXT_MAX_COLUMNS,
        "Showing the first 1,024 columns"
    );
    assert_eq!(
        text.page(0).unwrap().unwrap()[0].len(),
        LARGE_TEXT_MAX_COLUMNS
    );
}

#[test]
fn a_multibyte_character_split_between_ranges_reads_and_copies_whole() {
    let mut bytes = vec![b'a'; FIRST_SCREEN_BYTES as usize - 1];
    bytes.extend_from_slice("é\nlast é line\n".as_bytes());
    let text = loaded(&bytes, None);
    assert_eq!(text.view().error, None);
    let rows = lines(text.page(0).unwrap().unwrap());
    assert!(rows[0].ends_with('é'));
    assert_eq!(rows[1], "last é line");
    assert_eq!(block_on(text.copy()).unwrap().as_bytes(), &bytes[..]);
    let text = loaded(b"ok\n\xff\xfe\n", None);
    assert_eq!(text.page(0).unwrap(), Err(messages::NOT_UTF8.to_owned()));
    assert_eq!(block_on(text.copy()), Err(messages::NOT_UTF8.to_owned()));
}

#[test]
fn one_copy_runs_at_a_time() {
    let text = loaded(&numbered(100_000, 64), None);
    let mut first = text.copy();
    block_on(async {
        assert!(futures::poll!(&mut first).is_pending());
    });
    assert!(text.copying());
    assert_eq!(
        block_on(text.copy()),
        Err(messages::COPY_IN_PROGRESS.to_owned())
    );
    let copied = block_on(first).unwrap();
    assert_eq!(copied.len(), 6_400_000);
    assert!(!text.copying());
    assert_eq!(block_on(text.copy()).unwrap(), copied, "free again");
    // A dropped copy frees the slot too.
    let mut dropped = text.copy();
    block_on(async {
        assert!(futures::poll!(&mut dropped).is_pending());
    });
    drop(dropped);
    assert!(!text.copying());
}

#[test]
fn a_range_request_asks_for_its_bytes_only_without_credentials() {
    let request = range_request(
        "https://environment.test/api/assets/token/big.log?t=1",
        Some("r &="),
        16_384,
        4_210_687,
    )
    .unwrap();
    assert!(
        request == HttpRequest {
            method: "GET".into(),
            url:
                "https://environment.test/api/assets/token/big.log?t=1&workspace-revision=r+%26%3D"
                    .into(),
            headers: BTreeMap::from([("range".into(), "bytes=16384-4210687".into())]),
            body: Vec::new(),
            credentials: Credentials::Omit,
            max_response_bytes: 4_194_304,
        },
        "a range request: {}",
        request.url
    );
    assert_eq!(
        range_request("https://e.test/a", None, 0, 0)
            .unwrap()
            .max_response_bytes,
        1
    );
    assert_eq!(
        range_request("https://e.test/a", None, 5, 4).err(),
        Some(AssetReadError::Unavailable)
    );
    assert_eq!(
        range_request("not a url", None, 0, 1).err(),
        Some(AssetReadError::Unavailable)
    );
}

#[test]
fn the_index_never_retains_more_than_256_megabytes() {
    let mut half = numbered(1, 64);
    half = half.repeat((LARGE_TEXT_MAX_BYTES / 2) as usize / 64);
    let mut index = LargeTextIndex::new(None);
    index.push(half.clone()).unwrap();
    index.push(half).unwrap();
    assert_eq!(index.size(), LARGE_TEXT_MAX_BYTES);
    assert_eq!(index.push(vec![b'\n']), Err(messages::TOO_LARGE));
    assert_eq!(index.size(), LARGE_TEXT_MAX_BYTES);
}

#[test]
fn a_whole_file_answer_shorter_than_its_length_is_incomplete() {
    let text = LargeText::new(None);
    let fetch: RangeFetch = Rc::new(|_, _| {
        ready(Ok(range_response(
            200,
            &[("content-length", "10".into())],
            b"a\nb\n".to_vec(),
        )))
        .boxed_local()
    });
    block_on(text.load(fetch));
    assert_eq!(text.view().error.as_deref(), Some(messages::INCOMPLETE));
}

/// Two ranges that cancel out keep the total right but not the text: each range must start
/// where it was asked to and hold exactly the bytes it names.
#[test]
fn ranges_that_cancel_out_are_still_refused() {
    let size = (FIRST_SCREEN_BYTES + RANGE_CHUNK_BYTES + 100) as usize;
    let bytes = Rc::new(numbered(size / 64 + 1, 64)[..size].to_vec());
    type Tamper = fn(&[u8], u64, u64) -> HttpResponse;
    let cases: [(&str, Tamper); 2] = [
        ("shifted start", |bytes, start, end| {
            // The second range starts a byte late, the third a byte early.
            let total = bytes.len() as u64;
            let (from, to) = if start == FIRST_SCREEN_BYTES {
                (start + 1, end)
            } else {
                (start - 1, total - 1)
            };
            range_response(
                206,
                &[
                    ("content-range", format!("bytes {from}-{to}/{total}")),
                    ("etag", "v".into()),
                ],
                bytes[from as usize..=to as usize].to_vec(),
            )
        }),
        ("wrong length", |bytes, start, end| {
            // The second body has a byte more than it names, the third a byte fewer.
            let mut response = serve_range(bytes, "v", start, end);
            if start == FIRST_SCREEN_BYTES {
                response.body.push(b'x');
            } else {
                response.body.pop();
            }
            response
        }),
    ];
    for (name, tamper) in cases {
        let source = bytes.clone();
        let text = LargeText::new(None);
        let fetch: RangeFetch = Rc::new(move |start, end| {
            let response = if start == 0 {
                serve_range(&source, "v", start, end)
            } else {
                tamper(&source, start, end)
            };
            ready(Ok(response)).boxed_local()
        });
        block_on(text.load(fetch));
        assert_eq!(
            text.view().error.as_deref(),
            Some(messages::INCOMPLETE),
            "{name}"
        );
    }
}
