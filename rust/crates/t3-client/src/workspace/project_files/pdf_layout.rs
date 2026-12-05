//! Port of apps/web/src/components/files/pdfLayout.ts: the PDF viewer's continuous page layout,
//! zoom steps and find matching, and PdfViewer.tsx's limits.

/// TS `PDF_PAGE_GAP`.
pub const PDF_PAGE_GAP: f64 = 16.0;
/// TS `PDF_MIN_ZOOM`.
pub const PDF_MIN_ZOOM: f64 = 0.25;
/// TS `PDF_MAX_ZOOM`.
pub const PDF_MAX_ZOOM: f64 = 3.0;
const PDF_ZOOM_STEP: f64 = 0.25;
/// TS `MAX_FIND_TEXT`: the most text a search reads, over all pages.
pub const MAX_FIND_TEXT: usize = 4 * 1024 * 1024;
/// Rust only: the most pages drawn at once. TS draws the pages within one viewport above and two
/// below at the size they show; here each page is a fixed-size image from the helper, so at a
/// small zoom the window is cut to the pages nearest the current one.
pub const MAX_DRAWN_PAGES: usize = 10;

/// TS `pdfPageWidth`: the scale and width pages are drawn at; `None` fits the width.
pub fn pdf_page_width(viewport_width: f64, page_width: f64, zoom: Option<f64>) -> (f64, f64) {
    let fit = (viewport_width - 2.0 * PDF_PAGE_GAP).max(1.0);
    match zoom {
        Some(zoom) => (zoom, page_width * zoom),
        None => (fit / page_width, fit),
    }
}

/// TS `stepPdfZoom`, except that a non-finite scale is 100% (TS would return NaN).
pub fn step_pdf_zoom(scale: f64, direction: i8) -> f64 {
    // A scale that is no number is 100%, as the HTML dialog's zoom treats one.
    if !scale.is_finite() {
        return 1.0;
    }
    if direction > 0 {
        (scale + PDF_ZOOM_STEP).min(PDF_MAX_ZOOM)
    } else {
        (scale - PDF_ZOOM_STEP).max(PDF_MIN_ZOOM)
    }
}

/// TS `pdfPageOffsets`: each page's top, then the end of the last; ratios are height / width.
pub fn pdf_page_offsets(ratios: &[f64], width: f64) -> Vec<f64> {
    let mut offsets = Vec::with_capacity(ratios.len() + 1);
    offsets.push(PDF_PAGE_GAP);
    for ratio in ratios {
        let last = offsets[offsets.len() - 1];
        offsets.push(last + width * ratio + PDF_PAGE_GAP);
    }
    offsets
}

/// TS `currentPdfPage`.
pub fn current_pdf_page(offsets: &[f64], page_count: usize, scroll_top: f64) -> usize {
    (0..page_count)
        .find(|&index| {
            offsets
                .get(index + 1)
                .is_some_and(|end| *end > scroll_top + PDF_PAGE_GAP + 1.0)
        })
        .unwrap_or(0)
}

/// TS `visiblePdfPages`: the pages within one viewport above and two below, at most
/// [`MAX_DRAWN_PAGES`] of them, nearest `current` first kept.
pub fn visible_pdf_pages(
    ratios: &[f64],
    offsets: &[f64],
    scroll_top: f64,
    viewport_height: f64,
) -> Vec<usize> {
    let mut pages = (0..ratios.len())
        .filter(|&index| {
            offsets
                .get(index + 1)
                .is_some_and(|end| *end >= scroll_top - viewport_height)
                && offsets
                    .get(index)
                    .is_some_and(|top| *top <= scroll_top + viewport_height * 3.0)
        })
        .collect::<Vec<_>>();
    if pages.len() > MAX_DRAWN_PAGES {
        let current = current_pdf_page(offsets, ratios.len(), scroll_top);
        pages.sort_by_key(|&index| (index.abs_diff(current), index));
        pages.truncate(MAX_DRAWN_PAGES);
        pages.sort_unstable();
    }
    pages
}

/// TS `pdfPageScrollTop`.
pub fn pdf_page_scroll_top(offsets: &[f64], index: usize) -> f64 {
    (offsets.get(index).copied().unwrap_or(PDF_PAGE_GAP) - PDF_PAGE_GAP).max(0.0)
}

/// TS `pdfRestoredScrollTop`: where a remembered view puts the top of the scroll: its page's top
/// plus its offset into that page, scaled from the width it was saved at (`saved_width`) and kept
/// inside the page. A page past the last is the last; an offset that is no number is the page's
/// top.
pub fn pdf_restored_scroll_top(
    ratios: &[f64],
    width: f64,
    page: usize,
    offset: f64,
    saved_width: Option<f64>,
) -> f64 {
    let Some(last) = ratios.len().checked_sub(1) else {
        return 0.0;
    };
    let page = page.min(last);
    let offsets = pdf_page_offsets(ratios, width);
    let scaled = offset * width / saved_width.unwrap_or(width);
    // Rust's `min` would drop a NaN where TS's keeps it: neither scrolls anywhere sensible.
    let into = if scaled.is_finite() {
        scaled.min((width * ratios[page] - 1.0).max(0.0)).max(0.0)
    } else {
        0.0
    };
    offsets[page] - PDF_PAGE_GAP + into
}

/// TS `pdfFindIncludes`: case-insensitive, each whitespace run one space, and a hyphen that ends a
/// line between letters dropped, as pdf.js's own find does.
pub fn pdf_find_includes(text: &str, query: &str) -> bool {
    let needle = collapse_whitespace(&query.to_lowercase());
    if needle.trim().is_empty() {
        return false;
    }
    let lower = text.to_lowercase();
    let chars = lower.chars().collect::<Vec<_>>();
    let mut joined = String::with_capacity(lower.len());
    let mut index = 0;
    while index < chars.len() {
        // `(\p{L})-\n(?=\p{L})`: a word broken at a line's end is read whole.
        if chars[index] == '-'
            && chars.get(index + 1) == Some(&'\n')
            && index > 0
            && chars[index - 1].is_alphabetic()
            && chars
                .get(index + 2)
                .is_some_and(|next| next.is_alphabetic())
        {
            index += 2;
            continue;
        }
        joined.push(chars[index]);
        index += 1;
    }
    collapse_whitespace(&joined).contains(&needle)
}

/// JS `replace(/\s+/g, " ")`.
fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for c in text.chars() {
        if crate::view_logic::is_js_whitespace(c) {
            if !space {
                out.push(' ');
            }
            space = true;
        } else {
            out.push(c);
            space = false;
        }
    }
    out
}

/// TS: the toolbar's zoom text.
pub fn pdf_zoom_label(zoom: Option<f64>, scale: f64) -> String {
    match zoom {
        None => "Fit width".into(),
        Some(_) => format!("{}%", (scale * 100.0).round()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_width_leaves_the_gap_and_zoom_scales_the_page() {
        assert_eq!(pdf_page_width(632.0, 612.0, None), (600.0 / 612.0, 600.0));
        assert_eq!(pdf_page_width(10.0, 612.0, None), (1.0 / 612.0, 1.0));
        assert_eq!(pdf_page_width(632.0, 612.0, Some(1.5)), (1.5, 918.0));
        assert_eq!(pdf_zoom_label(None, 0.98), "Fit width");
        assert_eq!(pdf_zoom_label(Some(1.25), 1.25), "125%");
    }

    #[test]
    fn zoom_steps_a_quarter_between_a_quarter_and_three_times() {
        assert_eq!(step_pdf_zoom(1.0, 1), 1.25);
        assert_eq!(step_pdf_zoom(0.98, -1), 0.73);
        assert_eq!(step_pdf_zoom(2.9, 1), 3.0);
        assert_eq!(step_pdf_zoom(0.3, -1), 0.25);
        // A scale that is no number is 100% (TS would carry NaN into the layout).
        for scale in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(step_pdf_zoom(scale, 1), 1.0);
            assert_eq!(step_pdf_zoom(scale, -1), 1.0);
        }
    }

    #[test]
    fn pages_stack_with_gaps_and_the_current_page_follows_the_scroll() {
        let offsets = pdf_page_offsets(&[1.0, 2.0, 0.5], 100.0);
        assert_eq!(offsets, [16.0, 132.0, 348.0, 414.0]);
        assert_eq!(current_pdf_page(&offsets, 3, 0.0), 0);
        assert_eq!(current_pdf_page(&offsets, 3, 114.0), 0);
        assert_eq!(current_pdf_page(&offsets, 3, 115.0), 1);
        assert_eq!(current_pdf_page(&offsets, 3, 340.0), 2);
        assert_eq!(current_pdf_page(&offsets, 3, 10_000.0), 0);
        assert_eq!(pdf_page_scroll_top(&offsets, 1), 116.0);
        assert_eq!(pdf_page_scroll_top(&offsets, 0), 0.0);
        assert_eq!(pdf_page_scroll_top(&offsets, 9), 0.0);
    }

    #[test]
    fn pages_near_the_viewport_are_drawn_and_never_too_many() {
        let ratios = vec![1.0; 100];
        let offsets = pdf_page_offsets(&ratios, 100.0);
        // Each page and gap is 116 high: one viewport above, two below.
        assert_eq!(
            visible_pdf_pages(&ratios, &offsets, 1160.0, 232.0),
            (7..=15).collect::<Vec<_>>()
        );
        // At a small size many pages fit: the ten nearest the current one are drawn.
        let small = pdf_page_offsets(&ratios, 10.0);
        let drawn = visible_pdf_pages(&ratios, &small, 260.0, 600.0);
        assert_eq!(drawn.len(), MAX_DRAWN_PAGES);
        let current = current_pdf_page(&small, ratios.len(), 260.0);
        assert!(drawn.contains(&current));
        assert!(drawn.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn find_ignores_case_and_line_breaks_like_pdf_js() {
        assert!(pdf_find_includes("Quarterly Revenue", "quarterly revenue"));
        assert!(pdf_find_includes(
            "Quarterly\n  Revenue",
            "quarterly revenue"
        ));
        assert!(pdf_find_includes("conti-\nnuous scroll", "continuous"));
        assert!(!pdf_find_includes("2024-\n25 budget", "202425"));
        assert!(pdf_find_includes("ÉTÉ", "été"));
        assert!(!pdf_find_includes("anything", "   "));
        assert!(!pdf_find_includes("anything", ""));
        assert!(!pdf_find_includes("revenue", "profit"));
    }

    #[test]
    fn a_remembered_view_returns_to_its_page_at_any_width() {
        let ratios = [1.5, 2.0, 1.0];
        // Saved at 100 wide, 30 into the second page; shown at 200 wide.
        let offsets = pdf_page_offsets(&ratios, 200.0);
        assert_eq!(
            pdf_restored_scroll_top(&ratios, 200.0, 1, 30.0, Some(100.0)),
            offsets[1] - PDF_PAGE_GAP + 60.0
        );
        // Never past the page's own end, nor past the last page.
        assert_eq!(
            pdf_restored_scroll_top(&ratios, 200.0, 1, 1e9, Some(100.0)),
            offsets[1] - PDF_PAGE_GAP + 399.0
        );
        assert_eq!(
            pdf_restored_scroll_top(&ratios, 200.0, 99, 0.0, None),
            offsets[2] - PDF_PAGE_GAP
        );
        // A width of zero or an offset that is no number lands on the page's top.
        for (offset, saved) in [(10.0, Some(0.0)), (f64::NAN, None), (-5.0, None)] {
            assert_eq!(
                pdf_restored_scroll_top(&ratios, 200.0, 2, offset, saved),
                offsets[2] - PDF_PAGE_GAP,
                "{offset} {saved:?}"
            );
        }
        assert_eq!(pdf_restored_scroll_top(&[], 200.0, 3, 10.0, None), 0.0);
    }
}
