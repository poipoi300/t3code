use std::cell::RefCell;

use futures::executor::block_on;

use super::*;
use crate::screens::panel::file_formats::pdf_page::PageSize;

fn page(text: &str, width: f32, height: f32) -> PageWords {
    PageWords {
        size: PageSize::checked(width, height).expect("size"),
        text: text.to_owned(),
    }
}

/// What a search ended with, the pages it read, and what `first` heard.
type Searched = (
    Option<Result<Found, String>>,
    Vec<usize>,
    Vec<(usize, Vec<f64>)>,
);

/// Runs a search over `pages`, recording which pages were read and what `first` heard.
fn search(
    pages: Vec<Result<PageWords, String>>,
    query: &str,
    stop_after: Option<usize>,
) -> Searched {
    let count = pages.len();
    let pages = RefCell::new(pages.into_iter().map(Some).collect::<Vec<_>>());
    let read = RefCell::new(Vec::new());
    let heard = RefCell::new(Vec::new());
    let outcome = block_on(find_pages(
        count,
        query,
        |index| {
            read.borrow_mut().push(index);
            let page = pages.borrow_mut()[index].take().expect("read once");
            async move { page }
        },
        || stop_after.is_none_or(|last| read.borrow().len() <= last),
        |index, ratios| heard.borrow_mut().push((index, ratios.to_vec())),
    ));
    (outcome, read.into_inner(), heard.into_inner())
}

#[test]
fn find_reads_every_page_and_reports_the_first_match_with_the_shapes_before_it() {
    let (outcome, read, heard) = search(
        vec![
            Ok(page("Nothing here", 600.0, 300.0)),
            Ok(page("A long-\nwinded   Answer", 300.0, 600.0)),
            Ok(page("still nothing", 300.0, 300.0)),
            Ok(page("LONGWINDED answer again", 300.0, 300.0)),
        ],
        "longwinded ANSWER",
        None,
    );
    assert_eq!(read, [0, 1, 2, 3]);
    assert_eq!(heard, [(1, vec![0.5, 2.0])]);
    assert_eq!(
        outcome,
        Some(Ok(Found {
            pages: vec![1, 3],
            ratios: vec![0.5, 2.0, 1.0, 1.0],
        }))
    );
}

#[test]
fn find_stops_at_more_text_than_a_search_reads_counted_as_ts_counts_it() {
    // Two pages that are together one UTF-16 unit past the limit, though fewer UTF-8 bytes would
    // pass under a byte count of the same number and more would not under a char count.
    let half = "𝄞".repeat(MAX_FIND_TEXT / 4);
    let (outcome, read, _) = search(
        vec![
            Ok(page(&half, 300.0, 300.0)),
            Ok(page(&format!("{half}a"), 300.0, 300.0)),
            Ok(page("never read", 300.0, 300.0)),
        ],
        "a",
        None,
    );
    assert_eq!(outcome, Some(Err(TOO_MUCH_TEXT.to_owned())));
    assert_eq!(read, [0, 1]);
    // Exactly the limit is searched.
    let (outcome, _, _) = search(
        vec![
            Ok(page(&half, 300.0, 300.0)),
            Ok(page(
                &format!("{}a", "𝄞".repeat(MAX_FIND_TEXT / 4 - 1)),
                300.0,
                300.0,
            )),
        ],
        "a",
        None,
    );
    assert!(matches!(outcome, Some(Ok(Found { ref pages, .. })) if pages == &[1]));
}

#[test]
fn find_says_why_a_page_could_not_be_read_and_drops_a_stale_search() {
    let (outcome, read, _) = search(
        vec![
            Ok(page("text", 300.0, 300.0)),
            Err("Could not search this PDF.".to_owned()),
            Ok(page("text", 300.0, 300.0)),
        ],
        "text",
        None,
    );
    assert_eq!(outcome, Some(Err("Could not search this PDF.".to_owned())));
    assert_eq!(read, [0, 1]);
    let (outcome, read, heard) = search(
        vec![
            Ok(page("other", 300.0, 300.0)),
            Ok(page("text", 300.0, 300.0)),
            Ok(page("text", 300.0, 300.0)),
        ],
        "text",
        Some(1),
    );
    assert_eq!(outcome, None);
    assert_eq!(read, [0, 1]);
    assert!(heard.is_empty(), "a stale search reports nothing");
}

#[test]
fn the_find_status_reads_as_ts_writes_it() {
    assert_eq!(find_status(true, Some("ignored"), 3, 1), "Searching…");
    assert_eq!(
        find_status(false, Some("Could not search this PDF."), 0, 0),
        "Could not search this PDF."
    );
    assert_eq!(find_status(false, None, 0, 0), "0/0");
    assert_eq!(find_status(false, None, 3, 1), "2/3");
}

#[test]
fn unmeasured_pages_take_the_first_pages_shape() {
    assert_eq!(
        known_ratios(&[None, Some(2.0), None]),
        [DEFAULT_PAGE_RATIO, 2.0, DEFAULT_PAGE_RATIO]
    );
    assert_eq!(known_ratios(&[Some(0.5), None, Some(2.0)]), [0.5, 0.5, 2.0]);
}

#[test]
fn the_fifty_most_recently_viewed_files_are_remembered() {
    let position = |page| PdfPosition {
        page,
        offset: 0.0,
        zoom: None,
        left: 0.0,
        width: 600.0,
        page_width: 612.0,
        ratios: vec![1.0; 60],
    };
    for page in 0..MAX_POSITIONS {
        remember_position(&format!("file {page}"), position(page));
    }
    // Viewing the oldest again makes it the newest, so the second oldest goes first.
    remember_position("file 0", position(7));
    remember_position("file new", position(1));
    assert_eq!(remembered_position("file 0").map(|p| p.page), Some(7));
    assert_eq!(remembered_position("file 1"), None);
    assert_eq!(remembered_position("file 2").map(|p| p.page), Some(2));
    assert_eq!(remembered_position("file new").map(|p| p.page), Some(1));
    assert_eq!(POSITIONS.with_borrow(Vec::len), MAX_POSITIONS);
}
