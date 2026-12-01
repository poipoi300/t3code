//! TL-MARKDOWN-BASE: headless tests of Markdown root, prose typography, and hostile reply containment.
//! Start the app with `crate::support`.

use std::rc::Rc;
use std::sync::Mutex;
use std::time::SystemTime;

use nsh_base::text_view::Parser;
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::json;
use t3_client::thread_views::messages_timeline::{
    MessagesTimelineRowsInput, derive_messages_timeline_rows,
};
use t3_client::types::{EnvironmentId, ThreadId, ThreadKey};
use t3_client::view_logic::session::TimelineEntry;
use t3_ui::i18n::t;
use t3_ui::runtime::Shared;
use t3_ui::screens::thread::blocks::flatten::MessageFlattener;
use t3_ui::screens::thread::blocks::list::{BlockListOptions, messages_timeline};
use t3_ui::screens::thread::markdown::base::chat_markdown;

use crate::support::DESKTOP;

const AT: &str = "2026-11-14T12:00:00Z";

static FIXTURE_LOCK: Mutex<()> = Mutex::new(());
static PENDING_SOURCE: Mutex<String> = Mutex::new(String::new());

fn message(id: &str, source: &str) -> Rc<TimelineEntry> {
    Rc::new(
        serde_json::from_value(json!({
            "id": id,
            "kind": "message",
            "createdAt": AT,
            "message": {
                "id": id,
                "role": "assistant",
                "text": source,
                "streaming": false,
                "runId": null,
                "createdAt": AT,
                "updatedAt": AT
            }
        }))
        .expect("canonical timeline message"),
    )
}

fn control(label: &'static str, press: impl Fn() + 'static) -> impl IntoElement {
    nsh_base::button()
        .accessibility_label(Some(t(label).into()))
        .on_press(press)
        .child(text(t(label)))
}

#[component]
fn TimelineMarkdownFixture() -> impl IntoElement {
    use t3_client::ClientStore;
    use t3_ui::runtime::{Rt, backend::Unavailable, host::Choice};
    use t3_ui::state::nav::{Navigator, Route};
    t3_ui::theme::install(&Default::default());
    provide_context(t3_ui::theme::text_view_parts());
    provide_context(Rt::new(
        ClientStore::default(),
        Rc::new(Unavailable("fixture".into())),
        Choice::Demo,
    ));
    provide_context(Navigator::new(Route::Home));
    let source = signal(String::from("Safe ready message"));
    let rows = computed(move || {
        let projection = derive_messages_timeline_rows(&MessagesTimelineRowsInput {
            timeline_entries: vec![message("markdown-base", &source.get())],
            ..Default::default()
        });
        Shared(Rc::new(projection))
    });
    let services = t3_ui::screens::thread::timeline::TimelineServices::new(ThreadKey {
        environment: EnvironmentId("environment".into()),
        thread: ThreadId("markdown-base".into()),
    });
    let options = BlockListOptions::new(&services);
    view()
        .w_full()
        .h_full()
        .child(control("Inject", move || {
            let next = PENDING_SOURCE.lock().expect("pending source lock").clone();
            source.set(next);
        }))
        .child(messages_timeline(rows, options))
}

#[component]
fn DirectChatMarkdownFixture() -> impl IntoElement {
    t3_ui::theme::install(&Default::default());
    provide_context(t3_ui::theme::text_view_parts());
    let source = signal(String::from("Safe ready message"));
    view()
        .w_full()
        .h_full()
        .child(control("Inject", move || {
            let next = PENDING_SOURCE.lock().expect("pending source lock").clone();
            source.set(next);
        }))
        .child(chat_markdown(move || source.get(), || false))
}

fn render_in_timeline(source: &str, expect_text: &str) {
    let _guard = FIXTURE_LOCK.lock().expect("fixture lock");
    *PENDING_SOURCE.lock().expect("pending source lock") = source.to_owned();
    let mut app = Headless::start(EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        clock: nsh_core::time::Clock::manual(SystemTime::UNIX_EPOCH),
        ..EngineConfig::new(Root::of::<TimelineMarkdownFixture>())
    })
    .expect("engine starts");
    app.wait_for("Safe ready message").expect("ready");
    app.press("role:button[Inject]").expect("inject");
    app.wait_for(expect_text)
        .expect("timeline renders readable text");
}

fn render_in_chat_markdown(source: &str, expect_text: &str) {
    let _guard = FIXTURE_LOCK.lock().expect("fixture lock");
    *PENDING_SOURCE.lock().expect("pending source lock") = source.to_owned();
    let mut app = Headless::start(EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        clock: nsh_core::time::Clock::manual(SystemTime::UNIX_EPOCH),
        ..EngineConfig::new(Root::of::<DirectChatMarkdownFixture>())
    })
    .expect("engine starts");
    app.wait_for("Safe ready message").expect("ready");
    app.press("role:button[Inject]").expect("inject");
    app.wait_for(expect_text)
        .expect("chat_markdown renders readable text");
}

#[test]
fn normal_markdown_renders_prose_code_and_tables() {
    let sample = "\
# Release Summary

Paragraph with **bold**, `inline_code`, and a [link](https://example.com).

| Name | Status |
| ---- | ------ |
| guard | active |

```rust
fn ok() {}
```";
    render_in_timeline(sample, "Release Summary");
    render_in_chat_markdown(sample, "Release Summary");
}

#[test]
fn hostile_gfm_table_list_item_renders_without_panicking() {
    let hostile = "a\n-|\n- <";
    render_in_timeline(hostile, "a");
    render_in_chat_markdown(hostile, "a");
}

#[test]
fn hostile_setext_heading_non_parent_renders_without_panicking() {
    let hostile = "i\n-\n--\ne\n-";
    render_in_timeline(hostile, "text:/i/");
    render_in_chat_markdown(hostile, "text:/i/");
}

#[test]
fn round2_hostile_parser_panics_render_without_panicking() {
    let cases = [
        "[x](u (- \n))\n\nzq-after",
        "![](a (a@.a\n))\n\nzq-after",
        "![](a (\na@.a))\n\nzq-after",
        "zq-after\n\n<![C&#;",
        "zq-after\n\n<![CDATA\u{5e3}aaa&;",
    ];
    for hostile in cases {
        render_in_timeline(hostile, "zq-after");
        render_in_chat_markdown(hostile, "zq-after");
    }
}

#[test]
fn container_continuation_deep_html_and_oversized_tables_render_cleanly() {
    // Regression check: `a\n> ---` renders a thematic break, not literal `---` text.
    let quote_rule = Parser::new().markdown("a\n> ---");
    assert!(!quote_rule.plain_text().contains("---"));
    render_in_timeline("a\n> ---\n\nafter-rule", "after-rule");

    // Deep HTML nesting past MAX_DEPTH flattens to visible text instead of deleting it.
    let deep_html = format!(
        "{}<p>visible words</p>{}",
        "<div>".repeat(70),
        "</div>".repeat(70)
    );
    render_in_timeline(&deep_html, "visible words");
    render_in_chat_markdown(&deep_html, "visible words");

    // Oversized GFM and HTML tables degrade without exhausting memory.
    let gfm_wide = format!(
        "{}\n{}\n{}",
        "|a".repeat(2_000),
        "|-".repeat(2_000),
        "b\n".repeat(2_000)
    );
    render_in_timeline(&gfm_wide, "text:/a/");
    let html_wide = format!(
        "<table>\n<tr>{}</tr>\n{}</table>\n\nafter-table",
        "<td colspan=64>cell</td>".repeat(500),
        "<tr></tr>\n".repeat(1_500)
    );
    render_in_chat_markdown(&html_wide, "after-table");
}

#[test]
fn deep_nesting_near_and_past_bound_renders_without_stack_overflow() {
    for (depth, marker) in [
        (32usize, "near32"),
        (64usize, "at64"),
        (65usize, "past64"),
        (40_000usize, "x"),
    ] {
        let payload = if depth >= 40_000 {
            format!("{}<b>{marker}</b>", ">".repeat(depth))
        } else {
            format!("{}{marker}", ">".repeat(depth))
        };
        let pattern = format!("text:/{marker}/");
        render_in_timeline(&payload, &pattern);
        render_in_chat_markdown(&payload, &pattern);
    }

    // Even extreme depths (130k quote markers) must survive flattening and parsing cleanly.
    let extreme = format!("{}<b>x</b>", ">".repeat(130_000));
    let mut flattener = MessageFlattener::new("extreme");
    let flattened = flattener.replace("extreme", &extreme);
    assert!(!flattened.rows.is_empty());
    let doc = Parser::new().markdown(&extreme);
    assert!(doc.plain_text().contains('x'));
}

#[test]
fn generated_hostile_markdown_corpus_flattens_and_parses_without_panicking() {
    // Run on a 1 MiB stack to mirror wasm32's tight stack budget.
    let handle = std::thread::Builder::new()
        .name("markdown-guard-fuzz".into())
        .stack_size(1024 * 1024)
        .spawn(|| {
            const TOKENS: &[&str] = &[
                "\n", " ", "\t", ">", "> ", "-", "--", "---", "-|", "|", "|-", "<", "</", "<b>",
                "</b>", "<div>", "</div>", "<![C", "<![CDATA", "&#;", "&;", "\u{5e3}", "*", "_",
                "`", "```", "~", "[", "]", "(", ")", "![a](b)", "![](a (", "[x](u (", "a@.a", "#",
                "##", "1. ", "- ", "+ ", "a", "e", "i", "x", "\\", ":", "=",
            ];
            // Structured bug-class seeds mutated alongside random tokens so this corpus
            // exercises the exact crash families that fail on unpatched markdown-rs 1.0.0.
            const SEEDS: &[&str] = &[
                "a\n-|\n- <",
                "i\n-\n--\ne\n-",
                "[x](u (- \n))",
                "![](a (a@.a\n))",
                "![](a (\na@.a))",
                "<![C&#;",
                "<![CDATA\u{5e3}aaa&;",
            ];
            let mut state: u64 = 0x517c_c1b7_2722_0a95;
            let mut next = || {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state
            };

            let parser = Parser::new();
            for case in 0..3_000usize {
                let len = (next() as usize % 64) + 1;
                let mut doc = String::with_capacity(len * 3);
                if let Some(seed) = SEEDS.get(case) {
                    doc.push_str(seed);
                } else if case % 200 == 0 {
                    // Exceeds a 1 MiB stack on unpatched markdown-rs.
                    doc.push_str(&">".repeat(12_000));
                    doc.push_str("<b>x</b>");
                } else {
                    if case % 25 == 0 {
                        doc.push_str(SEEDS[(next() as usize) % SEEDS.len()]);
                        doc.push('\n');
                    }
                    for _ in 0..len {
                        let tok = TOKENS[(next() as usize) % TOKENS.len()];
                        doc.push_str(tok);
                    }
                }
                let mut flattener = MessageFlattener::new("fuzz");
                let _ = flattener.replace("fuzz", &doc);
                let _ = parser.markdown(&doc);
            }
        })
        .expect("spawn fuzz thread");
    handle.join().expect("fuzz pass must not panic or overflow");
}
