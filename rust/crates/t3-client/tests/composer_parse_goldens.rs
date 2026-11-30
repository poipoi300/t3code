//! What the composer's parsers make of ordinary source and of small versions of the hostile
//! shapes in `composer_parse_scaling.rs`. The expectations were written by the parsers as they
//! stood before they were made linear, so a difference here is a behaviour change.
//!
//! `T3_WRITE_GOLDENS=1` rewrites them.
#![allow(clippy::unwrap_used)]

use serde_json::{Value, json};
use t3_client::{
    thread_views::{
        composer::{
            editor::{BuildOptions, build_document, serialize_document},
            markdown_source::{EditorSelection, normalize_selection},
        },
        document::collect_atoms,
    },
    view_logic::session::thread_links::replace_thread_links,
};

const SOURCES: &[&str] = &[
    // The round trips of composer-rich-text-doc.test.ts, which the editor tests use.
    "",
    "\n\n",
    "plain text",
    "hello **bold** world",
    "a *italic* word and `code` here",
    "struck ~~out~~ now",
    "**`x`**",
    "*`x`*",
    "~~`x`~~",
    "**a `code` c**",
    "***bold italic*** keeps nesting",
    "line one\nline two",
    "trailing newline\n",
    "1. foo\n2. asdf\n",
    "- [ ] buy milk",
    "-   [ ]  buy milk",
    "\t-\t[x]\t\titem",
    "- [ ]  ",
    "- [ ]\n  - [ ] child",
    "  - [ ] first\n - [ ] second\n  - [ ] child",
    "**before @README.md after**",
    "*a **b** c*",
    "*a**b***",
    "**a*b***",
    "**a *b* c**",
    "literal \u{fffc} **before @README.md after**",
    "- [x] done\n- [ ] next",
    "- [ ] parent\n  - [ ] child\n  - [ ] sibling\n- [ ] uncle",
    "para\n- [ ] task\npara",
    "- [ ]No space stays literal",
    "-[ ] also literal",
    "@README.md explain this",
    "@\"docs/My File.md\" and $my-skill please",
    "snake_case stays literal",
    "unmatched ** stays literal",
    "**bold** then @README.md then *italic*",
    "- one\n- two",
    "* star\n+ plus",
    "1) paren\n2) paren",
    "3. starts at three\n4. four",
    "01. zero padded\n02. two",
    "- parent\n  - child\n  - sibling\n- uncle",
    "1. ordered\n   - bullet child\n2. next",
    "- outer\n  1. inner ordered\n  2. more\n- outer again",
    "> a\n> b\n\ntext",
    "## Heading",
    "```rs\nfn main() {}\n```",
    "---",
    "````ts\n```\n````",
    "~~~py\nx\n~~~\nprose",
    "```\nunclosed\n",
    // Atoms.
    "@file.rs $skill model:codex/custom \nnext",
    "😀 @README.md €skill model:codex/gpt-6 ",
    "[posts.$id.tsx](app/posts.%24id.tsx) ",
    "[a b.md](docs/a%20b.md) [x](http://x/x) [y](C:/y) [z](bad%zz/z) ",
    "[nested [label](dir/label) [label]](dir/label) ",
    "[label](t3-context://v1/thread/ctx_1) ![i](t3-context://v1/image/i)",
    "prefix [outer[inner](t3-context://v1/terminal/a) suffix",
    "(model:a/b(c) model:a/b) model:a/b. model:codex/x\n",
    "[Assistant quote](t3-citation://v1/e/t/m?text=q&start=0&end=2&prefix=&suffix=) after",
    "@foo/bar @decorator(x) $100k $1e5 ",
    "@\"file\n2. name\" and @\"a\nb\" $x$ ",
    // Formulas.
    "$x_i + **bold**$",
    r"\(\text{use @README.md and $browser} + **x**\)",
    "\\[\n**formula**\n\\]",
    "before $$a * b$$ after",
    "$$\na\n$$\n**b**",
    "```math\n**x**\n```\n**y**",
    "> ```math\n> x\n> ```",
    "$a$ $ b$ $c $ $$d$ e$$ $1$2 a$b,$c",
    "| a | $x |\n|---|---|\n| \\( b | c\\) |",
    "see http://x/$a$ and `$b$` and \\$c$ ",
    // Delimiters that open and close nothing.
    "`",
    "``` ` ``` `` `a`` b`",
    "a`b``c```d````e```f``g`",
    "[a]([a]([a](",
    "[a](<[a](<[a](<",
    "[a](x \"[a](x \"[a](x \"",
    "](](](()",
    "\\\\\\\\\\ \\( \\[ \\( x",
    "[[[[]]]] <<<> <a b> ****** __a__ ~~~~ *a *a *a",
    "[x](t3-thread://v1/[x](t3-thread://v1/",
    "[There](t3-thread://v2/there/t1) <t3-thread://v1/t1> https://app.t3.codes/threads/there/t1.",
    "[t](<https://app.t3.codes/threads/a/b>) [t](https://example.com/?next=https://app.t3.codes/threads/a/b)",
    "[t](x 'y') [t](<a\nb>) [t]((a) (b)) ``https://app.t3.codes/threads/a/b``",
];

fn outputs(source: &str) -> Value {
    let document = build_document(
        source,
        BuildOptions::default(),
        |name| Some((name.into(), None)),
        |_, _| true,
    );
    let atoms: Vec<_> = collect_atoms(source)
        .into_iter()
        .map(|atom| {
            json!([
                atom.range.start,
                atom.range.end,
                format!("{:?}", atom.kind),
                atom.value
            ])
        })
        .collect();
    let selected = normalize_selection(&document, EditorSelection::All, false, true);
    json!({
        "source": source,
        "serialized": serialize_document(&document).value,
        "document": document,
        "atoms": atoms,
        "selectedAll": selected.document,
        "links": replace_thread_links(source, |link, _| Some(format!("<{}>", link.thread.0))),
    })
}

#[test]
fn composer_parsers_keep_their_results() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/composer_parse_goldens.jsonl");
    if std::env::var_os("T3_WRITE_GOLDENS").is_some() {
        let lines: String = SOURCES
            .iter()
            .map(|source| format!("{}\n", outputs(source)))
            .collect();
        std::fs::write(&path, lines).unwrap();
    }
    let expected = std::fs::read_to_string(&path).unwrap();
    assert_eq!(expected.lines().count(), SOURCES.len());
    for (source, line) in SOURCES.iter().zip(expected.lines()) {
        let expected: Value = serde_json::from_str(line).unwrap();
        assert_eq!(outputs(source), expected, "{source:?}");
    }
}
