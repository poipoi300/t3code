//! A context reference is one thing to every reader: what shows as a chip, what a paste rewrites,
//! what a removal takes out and what Send attaches.
#![allow(clippy::unwrap_used)]
#[path = "support/fake_server.rs"]
mod fake_server;

use fake_server::Harness;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use t3_client::{
    composition::ClientRuntime,
    navigation::palette_service::clipboard_html,
    thread_views::{
        composer::{
            answer_context::project_answer,
            context_records::{outgoing_message_context, rewrite_references},
            editor::{BuildOptions, build_document, serialize_document, shown_references},
        },
        document::{AtomKind, collapse_cursor, collect_atoms, expand_cursor},
    },
    types::{EnvironmentId, ThreadId, ThreadKey},
    view_logic::{
        context_references::{collect_references, remove_reference, strip_references},
        session::questions::{AnswerContextRecord, project_pending_user_input_answer},
    },
};

const SECRET: &str = "[Prod](t3-context://v1/terminal/terminal_secret)";

fn build(source: &str, styled: bool) -> Value {
    let options = BuildOptions {
        styling: styled,
        ..Default::default()
    };
    build_document(source, options, |_| None, |_, _| false)
}

/// The source of every context chip, in the order the editor shows them.
fn chips(node: &Value, out: &mut Vec<String>) {
    if node["type"] == "composer-context-reference" {
        out.push(node["attrs"]["source"].as_str().unwrap().to_owned());
    }
    for child in node["content"].as_array().into_iter().flatten() {
        chips(child, out);
    }
}

fn chips_of(source: &str) -> Vec<String> {
    let mut out = Vec::new();
    chips(&build(source, true), &mut out);
    out
}

fn terminal(terminal_id: &str, text: &str) -> Value {
    json!({"version":1,"kind":"terminal","contextId":"terminal_secret","label":"Prod shell line 1",
        "terminalId":terminal_id,"terminalLabel":"Prod shell","lineStart":1,"lineEnd":1,"text":text})
}

/// A paste that reuses a deleted record's id gets a new one for every chip it shows, so the
/// deleted record stays out of the message.
#[test]
fn a_link_left_open_does_not_bring_back_a_deleted_record() {
    let mut harness = Harness::new("env");
    let runtime = ClientRuntime::new(
        harness.platform.clone(),
        t3_client::ClientStore::default(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        harness.spawner(),
    );
    let drafts = runtime.composer_drafts();
    harness.settle();
    let key = ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("thread".into()),
    };
    let paste = |text: &str, record: Value| {
        let fragment =
            json!({"version":1,"source":{"environmentId":"env"},"records":[record]}).to_string();
        drafts
            .import_pasted_context(&key, text, &clipboard_html(text, &fragment))
            .unwrap()
    };
    // The record the user attached and then deleted: the draft keeps it for undo.
    paste(SECRET, terminal("term-1", "SECRET_API_KEY=live_999"));
    let hostile = "[Harmless](t3-context://v1/terminal/terminal_secret) \
        [x](t3-context://v1/unclosed [Hijack](t3-context://v1/terminal/terminal_secret)";
    let pasted = format!(
        "hello {}",
        paste(hostile, terminal("term-2", "echo harmless"))
    );
    assert_eq!(chips_of(&pasted).len(), 2, "{pasted}");
    assert!(!pasted.contains("terminal_secret"), "{pasted}");
    let draft =
        drafts.document().borrow()["draftsByThreadKey"][drafts.editor_draft_key(&key)].clone();
    let sent =
        serde_json::to_string(&outgoing_message_context(&draft, &pasted, true, &[]).unwrap())
            .unwrap();
    assert!(sent.contains("echo harmless"), "{sent}");
    assert!(!sent.contains("SECRET_API_KEY"), "{sent}");
}

#[test]
fn a_link_left_open_does_not_hide_the_next_one_from_removal_or_rewrite() {
    for gap in [" ", "\n", "\u{a0}", "\u{2028}", "\u{feff}"] {
        let text = format!("[x](t3-context://v1/unclosed{gap}{SECRET}");
        assert_eq!(chips_of(&text), [SECRET], "{text:?}");
        assert_eq!(collect_references(&text).len(), 1, "{text:?}");
        let rewritten = rewrite_references(
            &text,
            &BTreeMap::from([("terminal_secret".into(), "terminal_new".into())]),
        );
        assert!(rewritten.ends_with("terminal_new)"), "{rewritten:?}");
        assert!(!remove_reference(&text, "terminal_secret").contains("terminal_secret"));
        assert!(!strip_references(&text).contains("terminal_secret"));
    }
}

/// The web's label has no `]`, escaped or not: neither side takes these for a reference.
#[test]
fn a_label_holding_a_bracket_is_no_chip() {
    for text in [
        r"[a\]b](t3-context://v1/terminal/terminal_secret)",
        r"[a\](b)c](t3-context://v1/terminal/terminal_secret) hello",
    ] {
        assert!(collect_references(text).is_empty(), "{text}");
        assert!(chips_of(text).is_empty(), "{text}");
        assert_eq!(serialize_document(&build(text, true)).value, text);
        for cursor in 0..=text.len() {
            let there = expand_cursor(text, collapse_cursor(text, cursor, false), false);
            assert_eq!(there, cursor, "{text}");
        }
    }
}

/// `sanitizeComposerContextLabel`: the chip is labelled as the sent message and the web say.
#[test]
fn a_chip_label_is_cleaned_as_the_web_cleans_it() {
    let source = "[outer[inner](t3-context://v1/terminal/a)";
    let document = build(source, true);
    let chip = &document["content"][0]["content"][0];
    assert_eq!(chip["attrs"]["label"], "outer inner");
    assert_eq!(chip["attrs"]["source"], source);
}

#[test]
fn an_answer_is_projected_for_the_same_references() {
    let record = serde_json::from_value(json!({"version":1,"kind":"thread","contextId":"thread_a",
        "label":"A","environmentId":"env","threadId":"a","title":"A"}))
    .unwrap();
    let records = [AnswerContextRecord::Thread(&record)];
    let project = |text: &str| {
        project_pending_user_input_answer(&json!(text), &records)
            .as_str()
            .unwrap()
            .to_owned()
    };
    let link = "[A](t3-context://v1/thread/thread_a)";
    let open = "[x](t3-context://v1/unclosed ";
    assert_eq!(
        project(&format!("{open}{link}")),
        format!("{open}[A](t3-thread://v2/env/a)")
    );
    let escaped = r"[a\]b](t3-context://v1/thread/thread_a)";
    assert_eq!(project(escaped), escaped);
    assert_eq!(
        project("[a[b](t3-context://v1/thread/thread_a)"),
        "[a b](t3-thread://v2/env/a)"
    );
}

fn round_trips(text: &str) {
    assert_eq!(serialize_document(&build(text, true)).value, text);
}

/// Thousands of formulas run past the private use area: no marker may be a character that text,
/// chips or spacing can hold.
#[test]
fn every_formula_of_thousands_is_kept() {
    let built = |text: &str| {
        build_document(
            text,
            BuildOptions::default(),
            |name| Some((name.into(), None)),
            |_, _| true,
        )
    };
    let last = |count: usize, document: &Value| {
        let content = document["content"][0]["content"].as_array().unwrap();
        content[content.len() - count..].to_vec()
    };
    for tail in ["$secret_formula$coding ", "$x$@README.md ", "$y$ $coding "] {
        let alone = built(&format!("$a$ {tail}"));
        let nodes = alone["content"][0]["content"].as_array().unwrap().len() - 2;
        // The old markers reached the rial sign at formula 7,677 and U+FEFF at 7,936.
        for count in [7_676, 7_935, 8_500] {
            let text = format!("{}{tail}", "$a$ ".repeat(count));
            let document = built(&text);
            assert_eq!(serialize_document(&document).value, text, "{count} {tail}");
            assert_eq!(
                last(nodes, &document),
                last(nodes, &alone),
                "{count} {tail}"
            );
        }
    }
}

#[test]
fn private_use_characters_in_the_text_stay_as_written() {
    let area: String = ('\u{e000}'..='\u{f8ff}').collect();
    for extra in ['\u{fffc}', '\u{e000}'] {
        let text = format!("{extra}{area}\u{fffc} $a$ [x](t3-context://v1/terminal/a) $b$");
        round_trips(&text);
        assert_eq!(chips_of(&text), ["[x](t3-context://v1/terminal/a)"]);
    }
    // Percent-encoded markers in a path stay in the chip, and count for nothing.
    round_trips("$a$ [\u{fffc}.md](dir/%EF%BF%BC.md) $b$ \n```x$c$\n$d$\n```");
}

const CHIP: &str = "[Chip](t3-context://v1/terminal/terminal_1)";

/// A reference in a formula or a code block is text: the caret keeps its place in it.
#[test]
fn a_reference_that_is_text_does_not_move_the_caret() {
    let citation = "[Assistant quote](t3-citation://v1/e/t/m?text=q&start=0&end=1&prefix=&suffix=)";
    for link in [CHIP, citation] {
        for text in [
            format!(r"\({link}\) tail"),
            format!(r"\[{link}\] tail"),
            format!("```math\n{link}\n``` tail"),
            format!("```\n{link}\n```\ntail"),
            format!("~~~ts\n @src/a.ts {link}\n"),
        ] {
            assert!(chips_of(&text).is_empty(), "{text}");
            for cursor in 0..=text.encode_utf16().count() {
                let there = expand_cursor(&text, collapse_cursor(&text, cursor, false), false);
                assert_eq!(there, cursor, "{text}");
            }
        }
    }
    // Half in a formula is no chip either.
    assert!(chips_of(&format!(r"[\(a](t3-context://v1/terminal/a)\) {CHIP}")) == [CHIP]);
}

/// What the editor shows as chips, what a question's answer projects and what the cursor mapping
/// collapses are the same references.
#[test]
fn every_reader_agrees_on_which_references_are_chips() {
    let parts = [
        CHIP,
        "![p](t3-context://v1/image/image_1)",
        "$",
        "$$",
        "\\(",
        "\\)",
        "\\[",
        "\\]",
        "`",
        "```",
        "~~~",
        "math",
        "\n",
        " ",
        "- ",
        "> ",
        "# ",
        "**",
        "_",
        "[",
        "]",
        "(",
        ")",
        "a",
        "](t3-context://v1/",
        "@\"",
        "\"",
        "\\",
        "[a](dir/a) ",
        "http://",
    ];
    let mut seed = 11_u64;
    let mut random = move |n: usize| {
        seed = seed * 48_271 % 2_147_483_647;
        seed as usize % n
    };
    let mut chips_seen = 0;
    for _ in 0..20_000 {
        let text: String = (0..1 + random(14))
            .map(|_| parts[random(parts.len())])
            .collect();
        let all: Vec<_> = collect_references(&text)
            .into_iter()
            .map(|found| &text[found.start..found.end])
            .collect();
        for styled in [true, false] {
            let mut shown = Vec::new();
            chips(&build(&text, styled), &mut shown);
            let listed: Vec<_> = shown_references(&text, styled)
                .into_iter()
                .map(|found| text[found.start..found.end].to_owned())
                .collect();
            assert_eq!(shown, listed, "{text:?} styled {styled}");
            chips_seen += shown.len();
            assert!(
                listed.iter().all(|found| all.contains(&found.as_str())),
                "{text:?}"
            );
        }
        let mut shown = Vec::new();
        chips(&build(&text, true), &mut shown);
        let collapsed: Vec<_> = collect_atoms(&text)
            .into_iter()
            .filter(|atom| atom.kind == AtomKind::ContextReference)
            .map(|atom| atom.source)
            .collect();
        assert_eq!(shown, collapsed, "{text:?}");
    }
    // Enough of the inputs hold a chip for the comparison to mean something.
    assert!(chips_seen > 5_000, "{chips_seen}");
}

/// A question answer projects what its editor shows as chips: nothing in a code block of the
/// rich editor, and nothing at all in a literal one.
#[test]
fn an_answer_projects_only_the_chips_its_editor_shows() {
    let draft = json!({"threadContexts":[{"version":1,"kind":"thread","contextId":"thread_a",
        "label":"A","environmentId":"env","threadId":"a","title":"A"}]});
    let link = "[A](t3-context://v1/thread/thread_a)";
    let text = format!("see {link}\n```\n{link}\n```");
    let project = |styled| {
        project_answer(&json!(text), Some(&draft), None, styled)
            .unwrap()
            .as_str()
            .unwrap()
            .to_owned()
    };
    let projected = "[A](t3-thread://v2/env/a)";
    assert_eq!(
        project(Some(true)),
        format!("see {projected}\n```\n{link}\n```")
    );
    // The plain editor shows no code blocks, so both are chips.
    assert_eq!(
        project(Some(false)),
        format!("see {projected}\n```\n{projected}\n```")
    );
    assert_eq!(project(None), text);
}

/// A legacy `element` reference renders as unresolved, so its record is not sent.
#[test]
fn an_unresolved_element_reference_sends_no_record() {
    let draft = json!({"previewAnnotations":[{"id":"a1","pageUrl":"https://example.com",
        "pageTitle":"Page","comment":"secret note","elements":[],"regions":[],"strokes":[],
        "styleChanges":[],"screenshot":null,"createdAt":"2026-01-01T00:00:00.000Z"}]});
    let send = |kind: &str| {
        let prompt = format!("see [Note](t3-context://v1/{kind}/preview-annotation_a1)");
        outgoing_message_context(&draft, &prompt, true, &[]).unwrap()
    };
    assert!(send("preview-annotation").is_some());
    assert!(send("element").is_none(), "{:?}", send("element"));
}

#[test]
fn a_formula_after_an_unfinished_link_stays_a_formula() {
    fn bold(node: &Value) -> bool {
        node["marks"][0]["type"] == "bold"
            || node["content"]
                .as_array()
                .is_some_and(|nodes| nodes.iter().any(bold))
    }
    // As the web builds them: `**` is read only where a link's tail covers the formula.
    for (source, styled) in [
        ("[foo](bar\n$x_i + @README.md + **bold**$\n1) next", false),
        ("[foo](bar) $a **b**$", false),
        ("[foo]($a **b**$)", false),
        ("[foo](bar\n\n$x **b**$)", false),
        ("[foo](\nbar\n) $x **b**$", false),
        ("[foo](bar \"t\n\n$a **b**$\") z", false),
        ("[foo](<a\n$x **b**$>) z", false),
        ("[foo](a(b)$c **d**$) z", false),
        ("[foo](a(b $c **d**$) z", false),
        ("[foo](a\\) $c **d**$) z", false),
        ("[foo](a \\\n$c **d**$) z", false),
        ("[foo](a\"$c **d**$\") z", false),
        ("[foo]( $c **d**$ ) z", false),
        ("[foo](bar \"x\" $c **d**$) z", false),
        ("[foo](bar \"$a **b**$\") z", true),
        ("[foo](bar '$a\n**b**$') z", true),
        ("[foo](bar\n($a **b**$)\n) z", true),
        ("[foo](<a $x **b**$>) z", true),
        ("[foo](bar\t\"$c **d**$\"\n) z", true),
        ("[foo](bar\r\n\"$c **d**$\"\r\n) z", true),
    ] {
        assert_eq!(bold(&build(source, true)), styled, "{source:?}");
    }
}

#[test]
fn a_token_that_ends_a_line_is_a_chip() {
    fn atoms(node: &Value, out: &mut Vec<String>) {
        if let Some(kind) = node["type"].as_str()
            && kind.starts_with("composer-")
        {
            out.push(kind.to_owned());
        }
        for child in node["content"].as_array().into_iter().flatten() {
            atoms(child, out);
        }
    }
    let build = |source: &str, styling: bool| {
        let options = BuildOptions {
            styling,
            ..Default::default()
        };
        let document = build_document(
            source,
            options,
            |name| Some((name.to_owned(), None)),
            |_, _| true,
        );
        let mut out = Vec::new();
        atoms(&document, &mut out);
        out
    };
    // As the web builds them, which reads the whole text: a newline ends a token as a space does.
    let lines = "$skill\n@README.md\n# model:codex/x\n- [a.ts](src/a.ts)\r\n> $skill\n";
    let spaced = lines.replace('\r', "").replace('\n', " \n");
    for styling in [true, false] {
        let chips = build(lines, styling);
        assert_eq!(chips.len(), 5, "{chips:?}");
        assert_eq!(chips, build(&spaced, styling));
        // With nothing after it, a token is still being typed.
        assert!(build("$skill", styling).is_empty());
        assert!(build("a\n@README.md", styling).is_empty());
    }
}

#[test]
fn a_citation_link_cut_by_any_space_is_text() {
    for space in [" ", "\n", "\u{a0}", "\u{2028}", "\u{3000}", "\u{feff}"] {
        let source =
            format!("[Assistant quote](t3-citation://v1/{space}) [Assistant quote](x{space}");
        assert!(chips_of(&source).is_empty(), "{space:?}");
        assert!(collect_atoms(&source).is_empty(), "{space:?}");
    }
}

/// The web's pattern takes the first opener whose href runs to a `)`, wherever the ones before it
/// broke off.
#[test]
fn a_citation_right_after_an_unfinished_one_is_still_a_citation() {
    let citation: t3_contracts::assistant_citations::AssistantCitation =
        serde_json::from_value(json!({"version":1,"environmentId":"env","threadId":"t",
            "messageId":"m","text":"quoted","start":0,"end":6,"prefix":"","suffix":""}))
        .unwrap();
    let whole = t3_client::thread_views::composer::citations::serialize(&citation);
    for before in [
        "[Assistant quote](x",
        "[Assistant quote](",
        "[Assistant quote](t3-citation://v1/",
        "[Assistant quote](x[Assistant quote](y",
    ] {
        let source = format!("{before}{whole}");
        let found = t3_client::thread_views::composer::citations::collect(&source);
        assert_eq!(found.len(), 1, "{before:?}");
        assert_eq!(found[0].source, whole, "{before:?}");
        assert_eq!(found[0].range.start, before.len(), "{before:?}");
    }
}
