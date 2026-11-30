//! Hostile prompt text must not crash the composer, and where a parser gives up it leaves text.
//! The timing side is in `composer_parse_scaling.rs`.
#![allow(clippy::unwrap_used)]

use serde_json::{Value, json};
use t3_client::{
    thread_views::{
        composer::editor::{BuildOptions, build_document, serialize_document},
        document::{AtomKind, collapse_cursor, collect_atoms, utf16_len},
    },
    view_logic::session::thread_links::replace_thread_links,
};

fn build(source: &str) -> Value {
    build_document(
        source,
        BuildOptions::default(),
        |name| Some((name.into(), None)),
        |_, _| true,
    )
}

fn depth(node: &Value) -> usize {
    let inside = node["content"]
        .as_array()
        .into_iter()
        .flatten()
        .map(depth)
        .max()
        .unwrap_or(0);
    inside + usize::from(node["type"].as_str().is_some_and(|t| t.ends_with("List")))
}

#[test]
fn a_reference_written_inside_a_citation_is_part_of_the_citation() {
    // The web's segments skip an atom that starts inside the one before it.
    let source = "[Assistant quote](t3-citation://v1/e/t/m?start=0&end=1&prefix=&suffix=\
                  &text=[x](t3-context://v1/thread/id) after";
    let atoms = collect_atoms(source);
    assert_eq!(
        atoms.iter().map(|atom| atom.kind).collect::<Vec<_>>(),
        [AtomKind::Citation]
    );
    assert_eq!(serialize_document(&build(source)).value, source);
    assert_eq!(collapse_cursor(source, utf16_len(source), false), 7);
}

#[test]
fn formulas_are_masked_once_as_on_the_web() {
    // With the inner formula masked, the dollars around it are still only text: the web's
    // builder bolds `a` here.
    let document = build(r"$x **a** \(://\) b$");
    assert_eq!(
        document["content"][0]["content"][1],
        json!({"type":"text","text":"a","marks":[{"type":"bold"}]})
    );
}

#[test]
fn formulas_that_each_complete_the_next_do_not_exhaust_the_stack() {
    let source = format!(r"{}\(://\){}", "$x ".repeat(2_000), " y$".repeat(2_000));
    assert_eq!(serialize_document(&build(&source)).value, source);
}

#[test]
fn a_list_nests_only_so_deep_and_keeps_its_source() {
    for marker in ["- a", "1. a", "- [ ] a"] {
        let source = (0..200)
            .map(|indent| format!("{}{marker}", " ".repeat(indent)))
            .collect::<Vec<_>>()
            .join("\n");
        let document = build(&source);
        assert_eq!(depth(&document), 32, "{marker}");
        assert_eq!(serialize_document(&document).value, source, "{marker}");
    }
}

#[test]
fn only_a_link_of_plausible_length_is_read_as_a_thread() {
    let replace = |source: &str| replace_thread_links(source, |_, _| Some("chip".into()));
    let long = format!("t3-thread://v1/{}", "t".repeat(8 * 1024));
    for source in [format!("[x]({long})"), format!("<{long}>")] {
        assert_eq!(replace(&source), source);
    }
    let fits = format!("t3-thread://v1/{}", "t".repeat(4 * 1024));
    assert_eq!(replace(&format!("[x]({fits}) <{fits}>")), "chip chip");
}

#[test]
fn a_long_percent_encoded_file_link_is_still_a_mention() {
    let source = format!("[a b](dir/{}a%20b) ", "d%C3%A9/".repeat(20_000));
    let atoms = collect_atoms(&source);
    assert_eq!(atoms.len(), 1);
    assert_eq!(atoms[0].kind, AtomKind::Mention);
    assert!(atoms[0].value.ends_with("é/a b"));
}

#[test]
fn links_that_share_one_enormous_encoded_href_stay_text_past_the_allowance() {
    // Every opener shares the closer, so decoding each href would cost the square of the text.
    let source = format!("{}%41)", " [A](x/".repeat(20_000));
    assert!(collect_atoms(&source).is_empty());
    assert_eq!(serialize_document(&build(&source)).value, source);
}
