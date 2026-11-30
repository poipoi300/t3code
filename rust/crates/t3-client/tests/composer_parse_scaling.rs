//! Hostile prompt text (a paste or a restored draft) must not freeze the composer: every parser
//! on its input path takes time near-linear in the text.
//!
//! Timings need an optimized build: `cargo test --release -p t3-client --test composer_parse_scaling`.
#![allow(clippy::unwrap_used)]

use std::{
    hint::black_box,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use t3_client::{
    operations::derive_thread_title_seed,
    thread_views::{
        composer::{
            context_records::outgoing_message_context,
            direction::composer_tree_directions,
            editor::{BuildOptions, build_document, reconcile_chips, serialize_document},
            markdown_source::{EditorSelection, SourceEditor, normalize_selection},
        },
        document::{Selection, collect_atoms, utf16_len},
        lists,
    },
    view_logic::{
        context_references::{provider_text_for_display, remove_reference},
        session::thread_links::replace_thread_links,
    },
};

const SIZES: [usize; 3] = [50_000, 200_000, 1_000_000];
/// Generous per size: the point is the shape of the curve, on any machine.
const BUDGETS: [Duration; 3] = [
    Duration::from_millis(500),
    Duration::from_secs(2),
    Duration::from_secs(10),
];
/// Below this a ratio between two sizes is noise.
const FLOOR: Duration = Duration::from_millis(60);
const TRIES: usize = 3;

fn repeat(unit: &str, length: usize) -> String {
    unit.repeat(length / unit.len() + 1)
        .chars()
        .take(length)
        .collect()
}

/// Lines of `unit` with an indent one wider each time, up to `length`.
fn staircase(unit: &str, length: usize) -> String {
    let mut text = String::with_capacity(length + 4096);
    let mut depth = 0;
    while text.len() < length {
        text.push_str(&" ".repeat(depth));
        text.push_str(unit);
        text.push('\n');
        depth += 1;
    }
    text
}

/// Names every family, for `T3_SCALING_ONLY` to be given one at a time.
#[test]
#[ignore = "lists the families"]
fn list_families() {
    for (family, _) in families() {
        println!("family:{family}");
    }
}

/// Backtick runs of every length from long to short, none of which closes another.
fn shrinking_backticks(length: usize) -> String {
    let mut text = String::with_capacity(length + 4096);
    let mut run = (2.0 * length as f64).sqrt() as usize;
    while text.len() < length && run > 0 {
        text.push_str(&"`".repeat(run));
        text.push('a');
        run -= 1;
    }
    text
}

/// A hostile text of about the length asked for.
type Shape = Box<dyn Fn(usize) -> String>;

fn families() -> Vec<(&'static str, Shape)> {
    fn of(unit: &'static str) -> Shape {
        Box::new(move |length| repeat(unit, length))
    }
    fn after(head: &'static str, unit: &'static str) -> Shape {
        Box::new(move |length| format!("{head}{}", repeat(unit, length)))
    }
    vec![
        ("backtick run", of("`")),
        ("spaced backticks", of("` ")),
        ("alternating backticks", of("a`b``c```")),
        ("shrinking backtick runs", Box::new(shrinking_backticks)),
        ("quoted backtick run", after("> ", "`")),
        ("indented fences", after("                ", "```x")),
        ("unclosed link", of("[a](")),
        ("unclosed angle link", of("[a](<")),
        ("unclosed titled link", of("[a](x \"")),
        ("labelled angle", of("[a](<x")),
        ("link closed once", {
            Box::new(|length| format!("{})", repeat("[a](", length)))
        }),
        ("angle opens", of("<")),
        ("nested brackets", of("[")),
        ("bracket pairs", of("[]")),
        ("link closers", of("](")),
        ("nested link parens", of("](()")),
        ("stars", of("*")),
        ("star words", of("*a ")),
        ("underscore words", of("_a ")),
        ("mixed delimiters", of("**_~~a ")),
        ("underscores", of("_")),
        ("underscore path", of("_a/")),
        ("tildes", of("~")),
        ("tilde fences", of("~~~a")),
        ("backslashes", of("\\")),
        ("tex parens", of("\\(")),
        ("tex brackets", of("\\[1")),
        ("dollar formulas", of("$a$ ")),
        ("double dollars", of("$$a ")),
        ("open dollars", of("$a")),
        ("unclosed math fences", of("```math\n")),
        ("bold words", of("**a** ")),
        ("code words", of("`a` ")),
        ("skills", of("$a ")),
        ("mentions", of("@a ")),
        ("quoted mentions", of("@\"a ")),
        ("multiline mentions", of("@\"a\nb\" ")),
        ("models", of("model:a/b ")),
        ("model words", of("model:a,")),
        ("model openers", of("(model:a/")),
        ("model brackets", after("model:a/", ")")),
        (
            "citation openers",
            of("[Assistant quote](t3-citation://v1/"),
        ),
        ("context openers", of("[a](t3-context://v1/")),
        ("context chips", of("[a](t3-context://v1/thread/x) ")),
        (
            "context chips and mentions",
            of("@b [a](t3-context://v1/thread/x) "),
        ),
        ("bare context closers", of("](t3-context://v1/thread/x)")),
        ("hosted links", of("https://app.t3.codes/threads/")),
        ("thread link openers", of("[x](t3-thread://v1/")),
        ("urls", of("www.a ")),
        ("private use", {
            Box::new(|length| {
                let mut text = "$a$ \u{fffc} ".to_owned();
                text.extend(
                    (0xe000..0xf900)
                        .filter_map(char::from_u32)
                        .cycle()
                        .take(length),
                );
                text
            })
        }),
        ("newlines", of("\n")),
        ("short lines", of("a\n")),
        ("headings", of("# a\n")),
        ("rules", of("---\n")),
        ("quote lines", of("> a\n")),
        ("deep quote", after("", ">")),
        ("deep quote lines", of(">>>>>>>> a\n")),
        ("list items", of("- a\n")),
        ("ordered items", of("1. a\n")),
        ("task items", of("- [ ] a\n")),
        ("nested lists", Box::new(|length| staircase("- a", length))),
        (
            "nested ordered lists",
            Box::new(|length| staircase("1. a", length)),
        ),
        ("fences", of("```\na\n```\n")),
        // Each masked formula completes the one around it.
        ("nesting formulas", {
            Box::new(|length| {
                let count = length / 6;
                format!("{}\\(://\\){}", "$x ".repeat(count), " y$".repeat(count))
            })
        }),
        // The most an opener may look at: a label at its limit before one near closer.
        ("long link labels", {
            Box::new(|length| repeat(&format!("{}](a/b)", "[".repeat(1_500)), length))
        }),
        ("long context labels", {
            Box::new(|length| {
                let label = "[".repeat(500);
                repeat(&format!("{label}](t3-context://v1/thread/x)"), length)
            })
        }),
        ("table rows", of("|a|---|\n")),
        // Link tails that share what ends them.
        ("link spacing", after("[a](x", "                ")),
        ("link angle tails", of("](<a> ")),
        ("link title tails", of("](a \"")),
        ("link paren titles", of("](a (")),
        ("link open destinations", of("](a(")),
        ("link spaced closers", after("", "](a \" \" ")),
        ("model without instance", of("model:/")),
        ("model unbalanced", after("model:a/", "))(")),
        ("ref markers", of("; ref=")),
        ("ref opened markers", of("[; ref=")),
        (
            "unclosed envelopes",
            of("[A: b; ref=x]\n\n<t3_context version=\"1\">\n<context kind=\"k\" id=\"x\""),
        ),
        ("indented code", of("    a\n")),
    ]
}

fn build(text: &str) -> Value {
    build_document(
        text,
        BuildOptions::default(),
        |name| Some((name.into(), None)),
        |_, _| true,
    )
}

/// What each way into the composer runs over the whole text.
type Operation = (&'static str, fn(&str));

const OPERATIONS: [Operation; 10] = [
    // A restored draft, a thread switch or a mode change: `ComposerEditor::reset`.
    ("open", |text| {
        let document = build(text);
        let map = serialize_document(&document);
        black_box(collect_atoms(&map.value));
        let end = map.flat_to_pm(map.doc_length);
        let editor = SourceEditor::new(document, Selection::caret(end));
        black_box(serialize_document(&editor.view().document));
    }),
    // A paste: the atom scan, the thread links an HTML fragment names, then the document.
    ("paste", |text| {
        black_box(collect_atoms(&format!("{text}\n")));
        black_box(replace_thread_links(text, |_, _| Some(String::new())));
        black_box(build(text));
    }),
    // Send reads the prompt once more for the chips it shows.
    ("send", |text| {
        let prompt = format!("{text} [a](t3-context://v1/terminal/x) ");
        black_box(outgoing_message_context(&json!({}), &prompt, true, &[]).unwrap());
    }),
    ("select all", |text| {
        let document = build(text);
        let selected = normalize_selection(&document, EditorSelection::All, false, true);
        black_box(selected.document);
    }),
    // Loaded resolvers restyle chips, and each change asks for the writing direction.
    ("reconcile", |text| {
        let document = build(text);
        black_box(composer_tree_directions(&document));
        black_box(reconcile_chips(&document, |_| None, |_, _| false));
    }),
    // A removed chip takes its reference out of the text.
    ("remove chip", |text| {
        black_box(remove_reference(text, "x"));
    }),
    // Enter and Tab on the last line.
    ("list keys", |text| {
        let end = utf16_len(text);
        black_box(lists::continuation_for_enter(text, end));
        black_box(lists::indent_for_tab(text, end, end));
        black_box(lists::outdent_for_tab(text, end, end));
    }),
    // Send on a new thread names it after the prompt.
    ("title", |text| {
        black_box(derive_thread_title_seed(text, &[], &[]));
    }),
    // A question answer as it is shown back.
    ("display", |text| {
        black_box(provider_text_for_display(text));
    }),
    // The message list of a prompt typed in plain mode.
    ("literal", |text| {
        let document = build_document(
            text,
            BuildOptions {
                literal: true,
                ..Default::default()
            },
            |_| None,
            |_, _| false,
        );
        black_box(serialize_document(&document));
    }),
];

#[test]
#[cfg_attr(debug_assertions, ignore = "timing: run with --release")]
fn every_parser_stays_near_linear_on_hostile_text() {
    let only = std::env::var("T3_SCALING_ONLY").unwrap_or_default();
    let mut failures = Vec::new();
    for (family, text) in families() {
        if !only.is_empty() && family != only {
            continue;
        }
        let mut times = [[None::<Duration>; SIZES.len()]; OPERATIONS.len()];
        for (size, length) in SIZES.into_iter().enumerate() {
            let text = text(length);
            for (at, (operation, run)) in OPERATIONS.into_iter().enumerate() {
                // An operation that already failed is not run at a larger size.
                if size > 0 && times[at][size - 1].is_none() {
                    continue;
                }
                let previous = size.checked_sub(1).and_then(|at_size| times[at][at_size]);
                // Four or five times the text may cost twice that, never its square.
                let ratio = (SIZES[size] / SIZES[size.saturating_sub(1)] * 2) as u32;
                let steep = |spent: Duration| {
                    previous.is_some_and(|previous| spent > previous.max(FLOOR) * ratio)
                };
                // The best of up to three runs: other work on the machine slows one of them,
                // a super-linear parser all of them.
                let mut spent = Duration::MAX;
                for _ in 0..TRIES {
                    let started = Instant::now();
                    run(&text);
                    spent = spent.min(started.elapsed());
                    if spent <= BUDGETS[size] && !steep(spent) {
                        break;
                    }
                }
                println!("{family:28} {operation:12} {length:>9} {spent:>12.1?}");
                if spent > BUDGETS[size] {
                    failures.push(format!("{family}/{operation}: {spent:.1?} at {length}"));
                } else if steep(spent) {
                    failures.push(format!(
                        "{family}/{operation}: {:.1?} to {spent:.1?} at {length}",
                        previous.unwrap_or_default()
                    ));
                } else {
                    times[at][size] = Some(spent);
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
