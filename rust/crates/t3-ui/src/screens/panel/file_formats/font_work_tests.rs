//! What the pre-check predicts for the tables of review round 2 (R2-1, R2-3), against what
//! ttf-parser does with the same tables. The pre-check is a fast path in front of the helper
//! process, so these pin where it agrees with ttf-parser, not what keeps the app safe.

use std::{sync::mpsc, thread, time::Duration};

use ttf_parser::{Face, GlyphId, OutlineBuilder};

use super::{
    font::FontSpecimen,
    font_fixtures::*,
    font_work::{CFF_LIMIT, GLYF_LIMIT, GlyphWork, UNBOUNDED},
    stop::Stop,
};

const HANG_GUARD: Duration = Duration::from_secs(30);

fn weight(font: &[u8], id: u16) -> u64 {
    let face = Face::parse(font, 0).expect("font");
    GlyphWork::new(&face).of(GlyphId(id))
}

#[derive(Default)]
struct Count(usize);

impl OutlineBuilder for Count {
    fn move_to(&mut self, _: f32, _: f32) {
        self.0 += 1;
    }
    fn line_to(&mut self, _: f32, _: f32) {
        self.0 += 1;
    }
    fn quad_to(&mut self, _: f32, _: f32, _: f32, _: f32) {
        self.0 += 1;
    }
    fn curve_to(&mut self, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32) {
        self.0 += 1;
    }
    fn close(&mut self) {
        self.0 += 1;
    }
}

/// Outline commands ttf-parser really emits for a glyph. Only for fonts small enough to run.
fn drawn(font: &[u8], id: u16) -> usize {
    let face = Face::parse(font, 0).expect("font");
    let mut count = Count::default();
    face.outline_glyph(GlyphId(id), &mut count);
    count.0
}

fn refused(font: Vec<u8>) -> bool {
    let (done, result) = mpsc::channel();
    thread::spawn(move || {
        done.send(FontSpecimen::decode(&font, &Stop::after(Duration::from_secs(3600))).is_none())
    });
    result.recv_timeout(HANG_GUARD).expect("decode finished")
}

fn top(operands: &[(Vec<u8>, &[u8])]) -> Vec<u8> {
    operands
        .iter()
        .flat_map(|(operand, operator)| operand.iter().chain(*operator).copied())
        .collect()
}

/// CharStrings given twice: the cheap one first, the one that calls `subroutines` last.
pub(super) fn repeated_charstrings(subroutines: &[Vec<u8>]) -> Vec<u8> {
    otf(
        b"CFF ",
        cff1_table(|at| Parts {
            top: top(&[
                (offset(at.at("cheap")), &[17]),
                (offset(6), &[]),
                (offset(at.at("private")), &[18]),
                (offset(at.at("calls")), &[17]),
            ]),
            blocks: vec![
                ("cheap", cff_index(&[vec![14]])),
                ("calls", cff_index(&[calls_subroutine_zero()])),
                ("private", private_with(subroutines, false)),
            ],
        }),
        1,
    )
}

/// An FDArray with no ROS: ttf-parser reads a SID-keyed font, whose subroutines are the Top
/// DICT's. The FDArray's one font DICT names a Private DICT with a trivial subroutine.
pub(super) fn fd_array_without_ros(subroutines: &[Vec<u8>]) -> Vec<u8> {
    otf(
        b"CFF ",
        cff1_table(|at| Parts {
            top: top(&[
                (offset(at.at("charstrings")), &[17]),
                (offset(6), &[]),
                (offset(at.at("private")), &[18]),
                (offset(at.at("array")), &[12, 36]),
            ]),
            blocks: vec![
                ("charstrings", cff_index(&[calls_subroutine_zero()])),
                ("private", private_with(subroutines, false)),
                ("trivial", private_with(&[vec![11]], false)),
                ("array", cff_index(&[font_dict(6, at.at("trivial"))])),
            ],
        }),
        1,
    )
}

#[test]
fn a_repeated_charstrings_operator_weighs_the_glyph_ttf_parser_draws() {
    // The last CharStrings entry wins in ttf-parser: a small chain shows which glyph is drawn.
    let small = repeated_charstrings(&subroutine_chain(3, 3));
    assert!(
        drawn(&small, 0) >= 9,
        "ttf-parser draws the glyph that calls subroutines"
    );
    assert!(
        weight(&small, 0) > 20,
        "and the pre-check weighs that glyph"
    );
    // R2-1 (a): 100-way fan-out nine deep from a few KB.
    let bomb = repeated_charstrings(&subroutine_chain(100, 9));
    assert!(weight(&bomb, 0) > CFF_LIMIT);
    assert!(refused(bomb));
}

#[test]
fn an_fd_array_without_ros_uses_the_top_dicts_private_dict() {
    let small = fd_array_without_ros(&subroutine_chain(3, 3));
    assert!(
        drawn(&small, 0) >= 9,
        "ttf-parser calls the Top DICT's subroutines"
    );
    assert!(
        (20..CFF_LIMIT).contains(&weight(&small, 0)),
        "weighed from the Top DICT's subroutines, not refused as unreadable"
    );
    let bomb = fd_array_without_ros(&subroutine_chain(100, 9));
    assert!(weight(&bomb, 0) > CFF_LIMIT);
    assert!(refused(bomb));
}

#[test]
fn a_component_that_names_no_glyph_still_costs_a_step() {
    let font = missing_components_font(4, 3);
    // Glyph 1: 1 + 3 steps. Glyph 0: 1 + 4 references to glyph 1.
    assert_eq!(weight(&font, 1), 4);
    assert_eq!(weight(&font, 0), 17);
    // R2-1 (b): 16,000 references to a glyph of 20,000 references to nothing.
    let bomb = missing_components_font(16_000, 20_000);
    assert!(weight(&bomb, 0) > GLYF_LIMIT);
    assert!(refused(bomb));
}

/// A CID-keyed font of two glyphs, both calling local subroutine 0. Font DICT 0's draws a line
/// and font DICT 1's is a bomb; `select` is the FDSelect table.
fn cid_font(select: Vec<u8>) -> Vec<u8> {
    otf(
        b"CFF ",
        cff1_table(|at| Parts {
            top: top(&[
                (vec![int(0), int(0), int(0)], &[12, 30]),
                (offset(at.at("charset")), &[15]),
                (offset(at.at("charstrings")), &[17]),
                (offset(at.at("array")), &[12, 36]),
                (offset(at.at("select")), &[12, 37]),
            ]),
            blocks: vec![
                ("charset", vec![0, 0, 1]),
                (
                    "charstrings",
                    cff_index(&[calls_subroutine_zero(), calls_subroutine_zero()]),
                ),
                ("line", private_with(&subroutine_chain(1, 1), false)),
                ("bomb", private_with(&subroutine_chain(100, 9), false)),
                (
                    "array",
                    cff_index(&[font_dict(6, at.at("line")), font_dict(6, at.at("bomb"))]),
                ),
                ("select", select.clone()),
            ],
        }),
        2,
    )
}

/// FDSelect format 0: one font DICT number per glyph.
fn select_format_0() -> Vec<u8> {
    vec![0, 0, 1]
}

/// FDSelect format 3: ranges of glyphs, then a sentinel.
fn select_format_3() -> Vec<u8> {
    vec![3, 0, 2, 0, 0, 0, 0, 1, 1, 0, 2]
}

#[test]
fn a_cid_keyed_font_follows_fdselect_to_the_font_dicts_subroutines() {
    for (format, select) in [("0", select_format_0()), ("3", select_format_3())] {
        let font = cid_font(select);
        assert!(
            (1..CFF_LIMIT).contains(&weight(&font, 0)),
            "format {format}: glyph 0 uses font DICT 0's line"
        );
        assert!(
            drawn(&font, 0) > 0,
            "format {format}: ttf-parser draws glyph 0"
        );
        assert!(
            weight(&font, 1) > CFF_LIMIT,
            "format {format}: glyph 1 uses font DICT 1's bomb"
        );
    }
}

/// CFF2 charstrings have no `endchar`.
fn cff2_glyph() -> Vec<u8> {
    let mut glyph = calls_subroutine_zero();
    glyph.pop();
    glyph
}

/// A CFF2 font of one glyph that calls local subroutine 0. Its font DICTs are, in order, one
/// with no local subroutines and one with `subroutines`; ttf-parser takes the first font DICT
/// that has any and ignores FDSelect, which says glyph 0 uses font DICT 0.
fn cff2_font(select: Vec<u8>, subroutines: &[Vec<u8>]) -> Vec<u8> {
    otf(
        b"CFF2",
        cff2_table(|at| Parts {
            top: top(&[
                (offset(at.at("charstrings")), &[17]),
                (offset(at.at("array")), &[12, 36]),
                (offset(at.at("select")), &[12, 37]),
                (offset(at.at("store")), &[24]),
            ]),
            blocks: vec![
                ("store", empty_variation_store()),
                ("charstrings", cff2_index(&[cff2_glyph()])),
                ("plain", private_without_subroutines()),
                ("local", private_with(subroutines, true)),
                (
                    "array",
                    cff2_index(&[font_dict(6, at.at("plain")), font_dict(6, at.at("local"))]),
                ),
                ("select", select.clone()),
            ],
        }),
        1,
    )
}

#[test]
fn a_cff2_font_uses_the_first_font_dicts_local_subroutines_whatever_fdselect_says() {
    // Formats 0, 3 and 4 all reach the first font DICT that has subroutines.
    let selects = [
        ("0", vec![0, 0]),
        ("3", vec![3, 0, 1, 0, 0, 0, 0, 1]),
        ("4", vec![4, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
    ];
    for (format, select) in selects {
        let small = cff2_font(select.clone(), &subroutine_chain(1, 1));
        assert!(
            (1..CFF_LIMIT).contains(&weight(&small, 0)),
            "format {format}: refused although ttf-parser draws it"
        );
        assert!(
            drawn(&small, 0) > 0,
            "format {format}: ttf-parser draws the glyph"
        );
        let bomb = cff2_font(select, &subroutine_chain(100, 9));
        assert!(
            weight(&bomb, 0) > CFF_LIMIT,
            "format {format}: the bomb is in the font DICT ttf-parser uses"
        );
    }
}

#[test]
fn an_accent_composite_glyph_is_refused() {
    // `endchar` with four operands is `seac`: it draws two other glyphs by character code.
    let accent = vec![int(0), int(0), int(-74), int(-73), 14];
    let font = cff_with(accent, &[]);
    assert_eq!(weight(&font, 0), UNBOUNDED);
    assert!(refused(font));
    // `endchar` with a width, or with nothing, is an ordinary glyph.
    let plain = cff_with(
        vec![int(5), int(0), int(0), 21, int(10), int(10), 5, 14],
        &[],
    );
    assert!((1..CFF_LIMIT).contains(&weight(&plain, 0)));
}
