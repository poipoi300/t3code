//! Office documents and PDFs through the real helper process: what no check inside the reader or
//! the rasterizer bounds, the helper's memory limit and the host's kill must.

use std::{sync::Arc, time::Duration};

use futures::{FutureExt, executor::block_on};
use t3_platform::isolated::{CallError, Launcher, Payload, Slots, Worker};

use super::{
    helper_tests::{ENTRY, Watch, exists, launcher},
    hostile,
    isolate::{Helper, open_office, open_pdf},
    office::{Block, Document, Limits, OfficeKind, Part, tests::docx},
    stop::Stop,
    wire,
};

const HANG_GUARD: Duration = Duration::from_secs(120);
const PAGES: &[u8] = include_bytes!("../../../../tests/fixtures/preview/pages.pdf");

fn nowhere() -> Helper {
    Helper::provided(
        Launcher::new("/nonexistent/helper", Vec::<String>::new()).slots(Slots::new(1)),
    )
}

#[test]
fn the_helper_answers_what_the_reader_reads_here() {
    for (kind, bytes) in [
        (
            OfficeKind::Word,
            include_bytes!("../../../../tests/fixtures/preview/report.docx").as_slice(),
        ),
        (
            OfficeKind::Workbook,
            include_bytes!("../../../../tests/fixtures/preview/book.xlsx"),
        ),
        (
            OfficeKind::Presentation,
            include_bytes!("../../../../tests/fixtures/preview/deck.pptx"),
        ),
    ] {
        let local = Document::open(kind, bytes, Limits::HELPER, &Stop::after(HANG_GUARD))
            .expect("opens here");
        let session = Arc::new(
            block_on(open_office(
                Helper::provided(launcher()),
                kind,
                Arc::new(bytes.to_vec()),
            ))
            .expect("opens in the helper"),
        );
        assert!(session.helper().is_some(), "{kind:?}");
        assert_eq!(session.outline, local.outline);
        for (section, info) in local.outline.sections.iter().enumerate() {
            for page in 0..info.pages {
                assert_eq!(
                    block_on(session.clone().part(section, page, 0)).ok(),
                    local.part(section, page, 0),
                    "{kind:?} {section} {page}"
                );
            }
        }
        assert!(block_on(session.clone().part(99, 0, 0)).is_err());
    }
}

#[test]
fn a_killed_document_helper_is_replaced_and_given_the_file_again() {
    let session = Arc::new(
        block_on(open_office(
            Helper::provided(launcher()),
            OfficeKind::Word,
            Arc::new(docx("<w:p><w:r><w:t>again</w:t></w:r></w:p>")),
        ))
        .expect("opens"),
    );
    let first = block_on(session.clone().part(0, 0, 0)).expect("page");
    let pid = session.helper().and_then(Worker::pid).expect("a helper");
    assert!(
        std::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status()
            .expect("kill the helper this test started")
            .success()
    );
    let again = block_on(session.clone().part(0, 0, 0));
    // The first call after the kill may meet the dead pipe; the next one has a new helper.
    let again = again
        .or_else(|_| block_on(session.clone().part(0, 0, 0)))
        .expect("page");
    assert_eq!(again, first);
    assert_eq!(again, Part::Blocks(vec![Block::Paragraph("again".into())]));
}

#[test]
fn office_refusals_cross_the_helper() {
    let refused = block_on(open_office(
        Helper::provided(launcher()),
        OfficeKind::Word,
        Arc::new(docx("<!DOCTYPE x>")),
    ))
    .err();
    assert_eq!(
        refused.as_deref(),
        Some("This document contains unsupported XML declarations.")
    );
}

#[test]
fn without_a_helper_documents_are_read_under_small_limits() {
    // The inline path runs on the blocking pool, which wants a runtime.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let _enter = runtime.enter();
    let session = block_on(open_office(
        nowhere(),
        OfficeKind::Word,
        Arc::new(docx("<w:p><w:r><w:t>inline</w:t></w:r></w:p>")),
    ))
    .expect("a small document");
    assert!(session.helper().is_none());
    let large = docx(&"<a/>".repeat(220_000));
    let refused = block_on(open_office(nowhere(), OfficeKind::Word, Arc::new(large))).err();
    assert_eq!(
        refused.as_deref(),
        Some("Documents this large or complex can't be previewed here.")
    );
}

#[test]
fn without_a_helper_a_pdf_is_refused_before_it_is_parsed() {
    let refused = block_on(open_pdf(nowhere(), Arc::new(hostile::pdf_content_bomb()))).err();
    assert_eq!(refused.as_deref(), Some("PDFs can't be previewed here."));
}

#[test]
fn a_pdf_is_refused_where_the_helpers_memory_limit_is_not_enforced() {
    let bytes = Arc::new(PAGES.to_vec());
    for os in ["macos", "windows"] {
        let helper = Helper::provided(launcher()).on(os);
        assert_eq!(
            helper.pdf_refusal(),
            Some("PDFs can't be previewed here."),
            "{os}"
        );
        let refused = block_on(open_pdf(helper, bytes.clone())).err();
        assert_eq!(
            refused.as_deref(),
            Some("PDFs can't be previewed here."),
            "{os}"
        );
    }
    // Other previews still use the helper there.
    let session = block_on(open_office(
        Helper::provided(launcher()).on("macos"),
        OfficeKind::Word,
        Arc::new(docx("")),
    ))
    .expect("opens");
    assert!(session.helper().is_some());
    let helper = Helper::provided(launcher()).on("linux");
    assert_eq!(helper.pdf_refusal(), None);
    assert!(block_on(open_pdf(helper, bytes)).is_ok());
}

/// As in a sandbox that refuses the call setting the limit: the host sees only that its OS
/// enforces one, and the helper finds that this one is not in force. The helper here is given no
/// limit to set; `t3_platform::isolated` tests how a refused call is found out.
#[test]
fn a_helper_without_its_memory_limit_draws_no_pdf() {
    let uncapped = Helper::provided(launcher().env(ENTRY, "uncapped"));
    assert_eq!(uncapped.pdf_refusal(), None);
    let refused = block_on(open_pdf(uncapped.clone(), Arc::new(PAGES.to_vec()))).err();
    assert_eq!(refused.as_deref(), Some("PDFs can't be previewed here."));
    // Other previews still use such a helper.
    let session =
        block_on(open_office(uncapped, OfficeKind::Word, Arc::new(docx("")))).expect("opens");
    assert!(session.helper().is_some());
}

const BUSY: &str = "Another PDF preview is still working. Try again when it finishes.";

#[test]
fn a_preview_that_gets_no_pdf_helper_in_time_says_busy_and_not_that_it_failed() {
    // One set of PDF slots, as the viewers of one process have.
    let helper = Helper::provided(launcher());
    let waiting = block_on(open_pdf(
        helper.clone().drawing_within(Duration::from_secs(3)),
        Arc::new(PAGES.to_vec()),
    ))
    .expect("opens");
    let busy = block_on(open_pdf(
        helper.clone(),
        Arc::new(hostile::pdf_form_fan_out()),
    ))
    .expect("opens");
    // One poll sends the request; its helper then draws until it is killed.
    let mut drawing = Box::pin(busy.page(0));
    assert!((&mut drawing).now_or_never().is_none());
    assert_eq!(block_on(waiting.page(1)).err().as_deref(), Some(BUSY));
    let opening = helper.clone().opening_within(Duration::from_millis(500));
    let refused = block_on(open_pdf(opening, Arc::new(PAGES.to_vec()))).err();
    assert_eq!(refused.as_deref(), Some(BUSY));
    // Once the other preview is closed, the same page draws.
    drop(drawing);
    drop(busy);
    assert!(
        block_on(waiting.page(1))
            .expect("page")
            .png
            .starts_with(b"\x89PNG")
    );
}

#[test]
fn a_pdf_page_that_runs_out_of_its_own_time_says_it_could_not_render() {
    let session = block_on(open_pdf(
        Helper::provided(launcher()).drawing_within(Duration::from_secs(1)),
        Arc::new(hostile::pdf_form_fan_out()),
    ))
    .expect("opens");
    assert_eq!(
        block_on(session.page(0)).err().as_deref(),
        Some("This PDF page could not render.")
    );
}

#[test]
fn pdf_previews_open_together_do_not_hold_a_helper_each() {
    // As two viewers build theirs.
    let open = || {
        block_on(open_pdf(
            Helper::with(Some(launcher())),
            Arc::new(PAGES.to_vec()),
        ))
        .expect("opens")
    };
    let first = open();
    let first_pid = first.helper().pid().expect("a helper");
    let second = open();
    assert!(!exists(first_pid), "the first helper made room");
    assert_eq!(first.helper().pid(), None);
    let second_pid = second.helper().pid().expect("a helper");
    // The first preview still pages: its helper is started again and given the file.
    assert!(
        block_on(first.page(1))
            .expect("page")
            .png
            .starts_with(b"\x89PNG")
    );
    assert!(!exists(second_pid), "and the second made room in turn");
}

#[test]
fn a_pdf_draws_in_the_helper() {
    let session = block_on(open_pdf(
        Helper::provided(launcher()),
        Arc::new(PAGES.to_vec()),
    ))
    .expect("opens");
    assert_eq!(session.pages, 2);
    let image = block_on(session.page(1)).expect("page");
    assert!(image.png.starts_with(b"\x89PNG"));
    assert_eq!((image.size.width, image.size.height), (300.0, 200.0));
    assert!(block_on(session.page(2)).is_err());
}

#[test]
fn a_pdf_reads_each_pages_text_in_the_helper() {
    let session = block_on(open_pdf(
        Helper::provided(launcher()),
        Arc::new(PAGES.to_vec()),
    ))
    .expect("opens");
    let second = block_on(session.text(1)).expect("text");
    assert_eq!(second.text.trim(), "Second page");
    assert_eq!((second.size.width, second.size.height), (300.0, 200.0));
    assert_eq!(
        block_on(session.text(2)).err().as_deref(),
        Some("Could not search this PDF.")
    );
}

/// The helper's limit on what it maps, over what it starts with, is 2 GiB.
const PEAK_RSS_KIB: u64 = 2 * 1024 * 1024 + 512 * 1024;

#[test]
fn a_pdf_content_bomb_costs_the_helper_and_no_more_than_its_limit() {
    let bytes = hostile::pdf_content_bomb();
    assert!(bytes.len() < 4 * 1024 * 1024, "{}", bytes.len());
    let session =
        Arc::new(block_on(open_pdf(Helper::provided(launcher()), Arc::new(bytes))).expect("opens"));
    let watch = Watch::of(session.clone(), |session| session.helper().pid());
    let outcome = block_on(session.page(0));
    let seen = watch.stop();
    eprintln!(
        "PROBE pdf content bomb: {:?}, helper pid {} used {:.2} s of CPU, peak RSS {} MiB",
        outcome.as_ref().map(|image| image.png.len()),
        seen.pid,
        seen.cpu,
        seen.rss_kib / 1024
    );
    assert_eq!(
        outcome.err().as_deref(),
        Some("This PDF page could not render.")
    );
    assert!(seen.rss_kib < PEAK_RSS_KIB, "{} KiB", seen.rss_kib);
    assert!(!exists(seen.pid), "the helper did not survive it");
}

/// Opens `bytes` in a helper under `deadline` and, when it opens, draws its first page.
fn bounded_pdf(name: &str, bytes: Vec<u8>, deadline: Duration) -> (Result<(), CallError>, u32) {
    let worker = Arc::new(Worker::new(launcher()));
    let watch = Watch::start(&worker);
    let opened = block_on(worker.call(
        Payload::new(wire::pdf_head(), Arc::new(bytes)),
        deadline,
        wire::MAX_REPLY,
    ));
    let outcome = match opened {
        Ok(reply) => match wire::read_pdf_reply(&reply).expect("a helper's reply") {
            Ok(_) => block_on(worker.call(
                Payload::from(wire::pdf_page_head(0)),
                deadline,
                wire::MAX_REPLY,
            ))
            .map(|_| ()),
            Err(_) => Ok(()),
        },
        Err(error) => Err(error),
    };
    let seen = watch.stop();
    eprintln!(
        "PROBE pdf {name}: {outcome:?}, helper used {:.2} s of CPU, peak RSS {} MiB",
        seen.cpu,
        seen.rss_kib / 1024
    );
    assert!(seen.rss_kib < PEAK_RSS_KIB, "{name}: {} KiB", seen.rss_kib);
    (outcome, seen.pid)
}

#[test]
fn a_pdf_that_fans_out_through_forms_is_killed_at_the_deadline() {
    let (outcome, pid) = bounded_pdf(
        "form fan-out",
        hostile::pdf_form_fan_out(),
        Duration::from_secs(2),
    );
    assert_eq!(outcome, Err(CallError::Deadline));
    assert!(!exists(pid), "pid {pid} still exists after the deadline");
}

#[test]
fn pdf_cycles_and_deep_nesting_end() {
    for (name, bytes) in hostile::pdf_cycles() {
        let (outcome, _) = bounded_pdf(name, bytes, HANG_GUARD);
        // Either an answer or a helper that died of it; never a wait to the deadline.
        assert!(
            matches!(outcome, Ok(()) | Err(CallError::Failed)),
            "{name}: {outcome:?}"
        );
    }
}
