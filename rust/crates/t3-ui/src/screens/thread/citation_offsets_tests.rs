use std::{
    ops::Range,
    sync::{Arc, Mutex},
};

use nsh_core::selection::{SelectionModel, SelectionTexts, TextPosition};
use t3_client::thread_views::{
    composer::reply::{create_assistant_text_selector, resolve_assistant_text},
    document::utf16_len,
};
use t3_contracts::{
    assistant_citations::AssistantCitation, base_schemas::MessageId,
    orchestration_v2::OrchestrationV2TurnItem,
};

use super::*;
use crate::screens::thread::{
    citations::provide_thread_citations,
    markdown::{base::parse_chat_markdown, links::MarkdownLinkPlugin},
};

const SOURCE: &str = "id:assistant-citation-source";
const CITE: &str = "id:assistant-selection-cite";

#[derive(Default)]
struct Driver {
    source: String,
    captured: Option<AssistantCitation>,
    saved_jump: Option<AssistantCitation>,
}

static MOUNT: Mutex<()> = Mutex::new(());
static DRIVER: Mutex<Option<Arc<Mutex<Driver>>>> = Mutex::new(None);

#[component]
fn CitationOffsetTimeline() -> impl IntoElement {
    use t3_contracts::rpc::{RpcMethod, WsOrchestrationV2SubscribeThreadRpc};

    let driver = DRIVER.lock().unwrap().take().expect("timeline driver");
    crate::theme::install(&Default::default());
    let tasks = crate::runtime::tasks::TaskOwner::here();
    let spawner: Spawner = Rc::new(move |future| tasks.spawn(future));
    let server = environment::FakeEnvironment::new("env", spawner.clone());
    server.set_shell(environment::shell(&[
        ("thread", "Quotes"),
        ("other-thread", "Long Thread Title Here"),
    ]));
    let mut snapshot = projection();
    snapshot["messages"] = json!([]);
    let item = json!({
        "id":"assistant-item","type":"assistant_message","threadId":"thread","runId":"first",
        "nodeId":null,"providerThreadId":"pt","providerTurnId":null,"nativeItemRef":null,
        "parentItemId":null,"ordinal":1,"status":"completed","title":null,"startedAt":AT,
        "completedAt":AT,"updatedAt":AT,"messageId":"assistant-message",
        "text":driver.lock().unwrap().source,"streaming":false
    });
    snapshot["turnItems"] = json!([item]);
    snapshot["visibleTurnItems"] = json!([{
        "position":0,"visibility":"local","sourceThreadId":"thread","sourceItemId":item["id"],
        "item":item
    }]);
    server.stream_snapshot(WsOrchestrationV2SubscribeThreadRpc::TAG, vec![
        json!({"kind":"snapshot","snapshotSequence":1,"projection":snapshot,"historyCursor":null,"hasMoreHistory":false}),
        json!({"kind":"synchronized"}),
    ]);
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        server.platform(),
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let key = ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("thread".into()),
    };
    let connect = client.clone();
    let opened = key.clone();
    spawner(
        async move {
            connect.pair(server.pairing()).await.unwrap();
            connect
                .settings()
                .update_client(
                    json!({"mathRenderingEnabled":true})
                        .as_object()
                        .unwrap()
                        .clone(),
                )
                .await
                .unwrap();
            connect.open_thread(&opened);
        }
        .boxed_local(),
    );

    provide_context(crate::runtime::services::settings::settings(&client));
    provide_context(Rt::new(store.clone(), Rc::new(client), Choice::Demo));
    provide_context(Navigator::new(Route::Thread(key.clone())));
    provide_thread_citations(key.clone());
    let state = ThreadCitations::for_thread(&key).unwrap();
    let request = state.open_action();
    let output = driver.clone();
    let open_inserted = request.clone();
    state.insert.replace(Some(Rc::new(move |citation| {
        output.lock().unwrap().captured = Some(citation.clone());
        open_inserted(citation);
        true
    })));
    let replace_key = key.clone();
    let keyboard = KeyOptions {
        when: nsh_core::keymap::When::Always,
        for_focus: true,
        ..Default::default()
    };
    let jump = driver.clone();
    on_key_with("f10", keyboard, move |_| {
        let citation = jump.lock().unwrap().saved_jump.take().unwrap();
        request(&citation);
    });
    on_key_with("f8", keyboard, move |_| {
        let text = driver.lock().unwrap().source.clone();
        state.request.set(None);
        let session = store.snapshot().environments[&replace_key.environment].session;
        store.update_thread(&replace_key, session, |thread| {
            let projection = Rc::make_mut(thread.projection.as_mut().unwrap());
            let OrchestrationV2TurnItem::AssistantMessage(assistant) =
                &mut projection.visible_turn_items[0].item
            else {
                panic!("missing assistant response");
            };
            assistant.text = text;
            true
        });
    });
    crate::ui::toast::toast_provider(
        view()
            .w_full()
            .h_full()
            .child(view().flex_1().min_h(px(700.)).child(timeline(key))),
        crate::ui::toast::Position::BottomRight,
    )
}

fn start(source: String) -> (Headless, Arc<Mutex<Driver>>) {
    let driver = Arc::new(Mutex::new(Driver {
        source,
        ..Driver::default()
    }));
    let _mount = MOUNT.lock().unwrap();
    *DRIVER.lock().unwrap() = Some(driver.clone());
    let mut config = EngineConfig {
        ui_sets: crate::registries(),
        viewport: size(px(1000.), px(920.)),
        ..EngineConfig::new(Root::of::<CitationOffsetTimeline>())
    };
    config.environment.os = nsh_core::platform::Os::Linux;
    config.clock = nsh_core::time::Clock::manual(std::time::SystemTime::UNIX_EPOCH).with_frames();
    let mut app = Headless::start(config).unwrap();
    app.first_render().unwrap();
    (app, driver)
}

fn send_selection(app: &mut Headless, event: &MountedSelection) {
    let id = app.screen().id(SOURCE).unwrap();
    send_selection_to(app, id, event);
}

fn replace(app: &mut Headless, driver: &Mutex<Driver>, source: String) {
    *driver.lock().unwrap() = Driver {
        source,
        ..Driver::default()
    };
    app.press_key("f8").unwrap();
}

fn quote(source: &str) -> String {
    source
        .split('\n')
        .map(|line| format!("> {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

struct Case {
    source: String,
    witness: String,
    needle: &'static str,
    occurrence: usize,
    fragment: Range<usize>,
}

fn next(seed: &mut u64) -> usize {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    (*seed >> 32) as usize
}

const ALLOWED_PREFIXES: &[&str] = &[
    "Ordinary **bold**, *emphasis*, ~~struck~~ and `inline words`.",
    "Use `src/main.rs` or `src/config.rs:20-40`.",
    "Open [main.rs](/workspace/project/src/main.rs) and [config.rs:20-40](/workspace/project/src/config.rs#L20-L40).",
    "Read [heading](#heading) or [mail](mailto:help@example.test).",
    "- bullet one\n- bullet two\n  - nested bullet\n    - deep bullet",
    "99. ordered item\n100. second item",
    "- [x] completed task\n- [ ] pending task",
    "1. first paragraph\n\n   Second paragraph.\n\n2. another item",
    "> nested quote\n>\n> another paragraph",
    "> [!NOTE]\n> alert body\n>\n> second paragraph",
    "```txt\ncode contents\n```",
    "    indented code contents",
    "```mermaid\ngraph TD\n```",
    "Use <kbd>Tab</kbd> <mark>marked</mark>, <sup>high</sup>, <sub>low</sub>, <small>small</small> and <u>underlined</u>.",
    "Before<br>after  \nnext line   ",
    "<div></div>\n\n<!-- comment -->",
    "# Heading",
    "朝 🦉 🧑‍🔬 o\u{0308} costs $10.",
];

fn generated(index: usize, random: &mut u64) -> Case {
    let prefix = ALLOWED_PREFIXES[(index + next(random)) % ALLOWED_PREFIXES.len()];
    let witness = format!("Sample{index}Ready");
    let needles = ["echo", "aaaa", "中文", "🦀", "e\u{0301}", "👨‍👩‍👧‍👦", "twin.rs"];
    let needle = needles[next(random) % needles.len()];
    let punctuation = [" ", " and ", " or ", ": "][next(random) % 4];
    let occurrence = next(random) % 2;
    // Use whole graphemes for the ZWJ and combining samples. Subranges of
    // ASCII samples exercise offsets within an attributed text span.
    let fragment = match needle {
        "echo" if next(random).is_multiple_of(2) => 1..3,
        "aaaa" => {
            let start = next(random) % 4;
            start..start + 1
        }
        _ => 0..needle.len(),
    };
    let suffix = match (needle, next(random) % 6) {
        ("twin.rs", _) => format!("`a/twin.rs`{punctuation}`b/twin.rs`"),
        (_, 0) => format!("**{needle}**{punctuation}*{needle}*"),
        (_, 1) => format!("`{needle}`{punctuation}`{needle}`"),
        (_, 2) => format!("~~{needle}~~{punctuation}<u>{needle}</u>"),
        (_, 3) => format!("<kbd>{needle}</kbd>{punctuation}<sup>{needle}</sup>"),
        (_, 4) => {
            format!("<mark color=\"#ee8181\">{needle}</mark>{punctuation}<small>{needle}</small>")
        }
        _ => format!("{needle}{punctuation}{needle}"),
    };
    let salt = next(random) % 10007;
    let bullet = if next(random).is_multiple_of(5) {
        "- "
    } else {
        ""
    };
    assert!(!prefix.contains(needle), "prefix shares {needle:?}");
    let mut source = match index % 4 {
        0 => format!("# Section\n{witness} {salt} {suffix} done."),
        1 => {
            let body = if needle == "twin.rs" {
                "<code>a/twin.rs</code> or <code>b/twin.rs</code>".to_owned()
            } else {
                format!("<b>{needle}</b>{punctuation}<em>{needle}</em>")
            };
            format!("<h2>Section</h2><p>{witness} {salt} {body} done.</p>")
        }
        _ => quote(&format!(
            "{prefix}\n\n{bullet}{witness} {salt} {suffix} done."
        )),
    };
    if next(random).is_multiple_of(3) {
        source = source.replace('\n', "\r\n");
    }
    Case {
        source,
        witness,
        needle,
        occurrence,
        fragment,
    }
}

struct MountedSelection {
    text: String,
    start: Option<u32>,
    runs: String,
}

fn mounted_event(model: &SelectionModel, texts: &MountedCitationTexts) -> MountedSelection {
    MountedSelection {
        text: model.text(texts),
        start: Some(model.start_offset(texts)),
        runs: model.selection_runs(texts),
    }
}

fn selection(
    texts: &MountedCitationTexts,
    needle: &str,
    occurrence: usize,
    fragment: Range<usize>,
) -> (usize, Range<u32>, MountedSelection) {
    let (index, byte) = (0..texts.len())
        .flat_map(|index| {
            texts
                .content(index)
                .match_indices(needle)
                .map(move |(at, _)| (index, at))
        })
        .nth(occurrence)
        .unwrap_or_else(|| {
            panic!(
                "missing occurrence {occurrence} of {needle:?} in {:?}",
                texts.0
            )
        });
    let content = texts.content(index);
    let range = utf16_len(&content[..byte + fragment.start]) as u32
        ..utf16_len(&content[..byte + fragment.end]) as u32;
    let mut model = SelectionModel::default();
    assert!(model.select_range(
        texts,
        TextPosition::new(index, range.start),
        TextPosition::new(index, range.end)
    ));
    let event = mounted_event(&model, texts);
    assert_eq!(event.text, needle[fragment]);
    (index, range, event)
}

fn backgrounds(run: &nsh_testing::LayoutText) -> Vec<Option<nsh_core::Color>> {
    let mut result = vec![None; utf16_len(&run.text.text)];
    for span in &run.text.spans {
        result[span.start as usize..span.end as usize]
            .fill(span.style.background.map(|background| background.color));
    }
    result
}

fn assert_painted(
    before: &MountedCitationTexts,
    after: &MountedCitationTexts,
    selected_index: usize,
    selected_range: Range<u32>,
    case: &Case,
) {
    assert_eq!(
        before.len(),
        after.len(),
        "highlight changed the native text runs"
    );
    for index in 0..before.len() {
        assert_eq!(before.content(index), after.content(index));
        let before = backgrounds(&before.0[index]);
        let after = backgrounds(&after.0[index]);
        let changed = before
            .iter()
            .zip(after)
            .enumerate()
            .filter_map(|(offset, (old, new))| (*old != new).then_some(offset as u32))
            .collect::<Vec<_>>();
        let expected = if index == selected_index {
            selected_range.clone().collect()
        } else {
            Vec::new()
        };
        assert_eq!(
            changed, expected,
            "background deltas in native text run {index} for {:?}",
            case.source
        );
    }
}

fn wait_for_witness(app: &mut Headless, witness: &str) {
    app.wait_until(witness, nsh_testing::WAIT, |screen| {
        screen.layout_nodes().iter().any(|node| {
            !node.hidden
                && node
                    .text
                    .as_ref()
                    .is_some_and(|run| run.text.text.contains(witness))
        })
    })
    .unwrap();
}

fn audit(app: &mut Headless, driver: &Mutex<Driver>, case: &Case, must_decline: bool) -> bool {
    wait_for_witness(app, &case.witness);
    let mounted = MountedCitationTexts::read(app.screen(), SOURCE);
    let (selected_index, selected_range, event) = selection(
        &mounted,
        case.needle,
        case.occurrence,
        case.fragment.clone(),
    );
    send_selection(app, &event);
    if !app.screen().matches(CITE).unwrap() {
        eprintln!(
            "declined {:?}: {:?}; mounted source spans: {:?}",
            case.source, event.runs, mounted.0[selected_index].text.source_spans
        );
        return false;
    }
    assert!(
        !must_decline,
        "unexpected Cite for {:?} at {:?}",
        case.source, event.start
    );
    app.press(CITE).unwrap();
    let saved = driver
        .lock()
        .unwrap()
        .captured
        .take()
        .expect("Cite submitted");
    let mut parsed = parse_chat_markdown(&case.source, false, true, &Default::default());
    MarkdownLinkPlugin {
        context: citation_link_context(),
    }
    .decorate_document(&mut parsed);
    let rendered = parsed.plain_text();
    let (at, _) = rendered
        .match_indices(case.needle)
        .nth(case.occurrence)
        .expect("authored occurrence");
    let expected = at + case.fragment.start..at + case.fragment.end;
    let selector = create_assistant_text_selector(
        &rendered,
        utf16_len(&rendered[..expected.start]),
        utf16_len(&rendered[..expected.end]),
    )
    .unwrap();
    assert_eq!(saved.message_id, MessageId("assistant-message".into()));
    assert_eq!(
        (saved.start, saved.end),
        (selector.start as u64, selector.end as u64),
        "{:?}, mounted offset {:?}",
        case.source,
        event.start
    );
    assert_eq!(saved.text, event.text);
    assert_eq!(
        resolve_assistant_text(&rendered, &saved),
        Some(expected),
        "{:?}",
        case.source
    );
    let original = backgrounds(&mounted.0[selected_index]);
    app.wait_until("the jump highlight", nsh_testing::WAIT, |screen| {
        let current = MountedCitationTexts::read(screen, SOURCE);
        current
            .0
            .get(selected_index)
            .is_some_and(|run| backgrounds(run) != original)
    })
    .unwrap_or_else(|error| panic!("{error}: {:?}", case.source));
    let after = MountedCitationTexts::read(app.screen(), SOURCE);
    assert_painted(&mounted, &after, selected_index, selected_range, case);
    true
}

fn generated_timeline_shard(start_index: usize) {
    let mut random = 0x532f_719a_fc23_667b ^ start_index as u64;
    let mut cases = (start_index..start_index + 768).map(|index| generated(index, &mut random));
    let first = cases.next().unwrap();
    let (mut app, driver) = start(first.source.clone());
    let mut captures = usize::from(audit(&mut app, &driver, &first, false));
    for case in cases {
        replace(&mut app, &driver, case.source.clone());
        captures += usize::from(audit(&mut app, &driver, &case, false));
    }
    assert_eq!(captures, 768);
    eprintln!(
        "Seed range {start_index}..{}: {captures}/768 captures matched and painted",
        start_index + 768
    );
}

#[test]
fn citation_generated_timeline_0() {
    generated_timeline_shard(0);
}
#[test]
fn citation_generated_timeline_1() {
    generated_timeline_shard(768);
}
#[test]
fn citation_generated_timeline_2() {
    generated_timeline_shard(1536);
}
#[test]
fn citation_generated_timeline_3() {
    generated_timeline_shard(2304);
}

const R21_PROBES: &[(&str, &str, u32)] = &[
    ("# `src/main.rs`\nWitness aaaa", "a", 17),
    ("> `src/main.rs`\n>\n> Witness aaaa", "a", 17),
    ("- `src/main.rs`\n- Witness aaaa", "a", 19),
    ("- [ ] `src/main.rs`\n- [ ] Witness aaaa", "a", 17),
    ("`src/main.rs`\n# Witness aaaa", "a", 17),
    ("# `src/main.rs`\nWitness 中中", "中", 17),
];

const R22_PROBES: &[(&str, &str, u32)] = &[
    ("# [](#anchor)\nWitness aaaa", "a", 8),
    ("# [](mailto:test@example.test)\nWitness aaaa", "a", 8),
    ("# <kbd></kbd>\nWitness aaaa", "a", 8),
    ("[](#anchor)\n# Witness aaaa", "a", 8),
    ("<p><kbd></kbd></p><p>Witness aaaa</p>", "a", 8),
    ("<p><a href=\"#anchor\"></a></p><p>Witness aaaa</p>", "a", 8),
    (
        "<h1><a href=\"#anchor\"></a></h1><p>Witness aaaa</p>",
        "a",
        8,
    ),
    ("<pre></pre><p>Witness aaaa</p>", "a", 8),
    ("```txt\n```\n<kbd>x</kbd> Witness aaaa", "a", 10),
    ("<div>\n\n```txt\n```\n\nWitness aaaa\n\n</div>", "a", 8),
    ("> [](#anchor)\n# Witness aaaa", "a", 8),
    ("- [](#anchor)\n# Witness aaaa", "a", 10),
    ("# [](#a)\n# [](#b)\nWitness foo foo", "foo", 8),
];

#[derive(Clone)]
struct Tok {
    text: String,
    unit: &'static str,
    id: usize,
}

const UNITS: [&str; 4] = ["a", "中", "🦀", "e\u{0301}"];

fn scan_tokens(source: &str) -> Vec<Tok> {
    let mut out = Vec::new();
    let bytes = source.as_bytes();
    let mut i = 0;
    while i + 4 <= bytes.len() {
        if bytes[i] == b'n' && bytes[i + 1..i + 4].iter().all(u8::is_ascii_digit) {
            let id: usize = source[i + 1..i + 4].parse().unwrap();
            for unit in UNITS {
                let text = format!("n{id:03}{}", unit.repeat(4));
                if source[i..].starts_with(&text) {
                    out.push(Tok { text, unit, id });
                    break;
                }
            }
        }
        i += 1;
    }
    out
}

struct Gen {
    seed: u64,
    n: usize,
}

impl Gen {
    fn r(&mut self, n: usize) -> usize {
        next(&mut self.seed) % n
    }
    fn tok(&mut self) -> String {
        self.n += 1;
        let unit = UNITS[self.r(4)];
        format!("n{:03}{}", self.n, unit.repeat(4))
    }
    fn inline(&mut self) -> String {
        let t = self.tok();
        match self.r(38) {
            0..=2 => t,
            3 => format!("<mark>{t}</mark>"),
            4 => format!("**{t}**"),
            5 => format!("*{t}*"),
            6 => format!("~~{t}~~"),
            7 | 8 => format!("`{t}`"),
            9 => format!("<kbd>{t}</kbd>"),
            10 => format!("[{t}](#anchor)"),
            11 => format!("[{t}](mailto:a@b.test)"),
            12 => format!("<sup>{t}</sup>"),
            13 => format!("<del>{t}</del>"),
            14..=16 => format!("`a/{t}.rs`"),
            17 => format!("`a/{t}.rs:3-9`"),
            18 => format!("[a/{t}.rs](/repo/a/{t}.rs)"),
            19 => format!("<u>{t}</u>"),
            20 => format!("[go {t}](https://example.test/x)"),
            21 => format!("**`{t}`**"),
            22 => format!("{t}&amp;"),
            23 => format!("&lt;{t}&gt;"),
            24 => format!("<small>{t}</small>"),
            25 => format!("`a/{t}.rs` `b/{}.rs`", self.tok()),
            26 => format!("`a/{t}.rs``b/{}.rs`", self.tok()),
            27 => format!("{t}\u{200b}"),
            28 => format!("\u{0301}{t}"),
            29 => format!("[{t}](t3-thread://v1/other-thread)"),
            30 => format!("[`a/{t}.rs`](#anchor)"),
            31 => format!("**`a/{t}.rs`**"),
            32 => format!("*[a/{t}.rs](/repo/a/{t}.rs)*"),
            33 => format!("<kbd>a/{t}.rs</kbd>"),
            34 => format!("<https://example.test/{t}>"),
            35 => format!("https://example.test/{t}"),
            36 => format!("[**{t}** `a/{}.rs`](mailto:a@b.test)", self.tok()),
            _ => format!("**[{t}](#a)**"),
        }
    }
    fn sep(&mut self) -> &'static str {
        [
            " ", " ", " ", " ", "", "\n", "  \n", "\\\n", " and ", "\u{200b}", "\u{a0}", "&nbsp;",
            "\t", "<br>", " &amp; ", "\u{0301}", " 🦀 ", "   ", "\u{3000}", "&#8203;",
        ][self.r(20)]
    }
    fn inlines(&mut self, n: usize) -> String {
        let mut out = String::new();
        if self.r(8) == 0 {
            out.push_str(["&nbsp;", "\u{200b}", "\u{0301}", "e\u{0301} ", "🦀 "][self.r(5)]);
        }
        for i in 0..n {
            if i > 0 {
                out.push_str(self.sep());
            }
            out.push_str(&self.inline());
        }
        match self.r(10) {
            0 => out.push_str("   "),
            1 => out.push('\t'),
            2 => out.push_str("&nbsp;"),
            3 => out.push('\u{200b}'),
            4 => out.push_str("  "),
            _ => {}
        }
        out
    }
    fn code(&mut self) -> String {
        let info = [
            "",
            "",
            "txt",
            "rust",
            "js title=\"x.js\"",
            "diff",
            "mermaid",
            "md",
            "json",
            "sh",
            "text title=\"a b.txt\"",
        ][self.r(11)];
        let mut lines = Vec::new();
        for _ in 0..1 + self.r(4) {
            lines.push(match self.r(8) {
                0 => String::new(),
                1 => "  ".into(),
                2 => "\ttab".into(),
                3 => "trail   ".into(),
                4 | 5 => format!("x {} y", self.tok()),
                _ => "let a = 1;".into(),
            });
        }
        if self.r(5) == 0 {
            lines.insert(0, String::new());
        }
        format!("```{info}\n{}\n```", lines.join("\n"))
    }
    fn prefix_lines(text: &str, first: &str, rest: &str) -> String {
        text.split('\n')
            .enumerate()
            .map(|(i, line)| {
                let lead = if i == 0 { first } else { rest };
                if line.is_empty() {
                    lead.trim_end().to_owned()
                } else {
                    format!("{lead}{line}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
    fn list(&mut self, depth: usize) -> String {
        let ordered = self.r(3) == 0;
        let task = !ordered && self.r(4) == 0;
        let loose = self.r(3) == 0;
        let start = [1usize, 3, 99, 0, 123456789, 9][self.r(6)];
        let delim = ['.', ')'][self.r(2)];
        let mut items = Vec::new();
        for i in 0..1 + self.r(3) {
            let mut marker = if ordered {
                format!("{}{delim}", start + i)
            } else {
                ["-", "*", "+"][self.r(3)].to_owned()
            };
            if task {
                marker.push_str(["[x]", "[ ]", "[X]"][self.r(3)].to_owned().as_str());
                marker.insert(marker.len() - 3, ' ');
            }
            let blocks: Vec<String> = (0..1 + self.r(2)).map(|_| self.block(depth + 1)).collect();
            let body = blocks.join(if loose || self.r(2) == 0 {
                "\n\n"
            } else {
                "\n"
            });
            let pad = " ".repeat(marker.len() + 1);
            items.push(Self::prefix_lines(&body, &format!("{marker} "), &pad));
        }
        items.join(if loose { "\n\n" } else { "\n" })
    }
    fn quote(&mut self, depth: usize) -> String {
        let blocks: Vec<String> = (0..1 + self.r(3)).map(|_| self.block(depth + 1)).collect();
        let mut body = blocks.join("\n\n");
        if self.r(4) == 0 {
            body = format!(
                "[!{}]\n{body}",
                ["NOTE", "TIP", "WARNING", "CAUTION", "IMPORTANT"][self.r(5)]
            );
        }
        Self::prefix_lines(&body, "> ", "> ")
    }
    fn html(&mut self, depth: usize) -> String {
        match self.r(12) {
            0 => {
                let n = 1 + self.r(2);
                format!("<p>{}</p>", self.inlines(n))
            }
            1 => format!("<div>\n\n{}\n\n</div>", self.block(depth + 1)),
            2 => format!(
                "<ul><li>{}</li><li>{}</li></ul>",
                self.inline(),
                self.inline()
            ),
            3 => format!("<h2>{}</h2><p>{}</p>", self.inline(), self.inline()),
            4 => format!("<blockquote><p>{}</p></blockquote>", self.inline()),
            5 => format!("<pre>{}</pre>", self.tok()),
            6 => format!(
                "<p>  {}  <b>{}</b>\n   {}  </p>",
                self.tok(),
                self.tok(),
                self.tok()
            ),
            7 => format!("<p>{}<br>{}</p>", self.tok(), self.tok()),
            8 => format!("<ol><li><p>{}</p></li></ol>", self.tok()),
            9 => format!("<p>&lt;{}&gt; &amp; {}</p>", self.tok(), self.tok()),
            10 => format!("<p>{}</p><p></p><p>{}</p>", self.tok(), self.tok()),
            _ => format!("<div>{}</div>", self.inlines(2)),
        }
    }
    fn misc(&mut self) -> String {
        match self.r(16) {
            0 => "---".into(),
            1 => "<hr>".into(),
            2 => "$$\nx\n$$".into(),
            3 => format!("| h |\n|---|\n| {} |", self.inline()),
            4 => format!(
                "<details><summary>{}</summary>\n\n{}\n</details>",
                self.tok(),
                self.tok()
            ),
            5 => "#".into(),
            6 => ">".into(),
            7 => "-".into(),
            8 => "<ul></ul>".into(),
            9 => "<!-- c -->".into(),
            10 => "![](local.png)".into(),
            11 => format!("note[^1] {}\n\n[^1]: body", self.tok()),
            12 => "[ref]: http://x.test".into(),
            13 => "$x+1$".into(),
            14 => "\u{fffc}".into(),
            _ => "<br>".into(),
        }
    }
    fn block(&mut self, depth: usize) -> String {
        let k = if depth >= 3 { self.r(6) } else { self.r(24) };
        match k {
            0..=3 => {
                let n = 1 + self.r(3);
                self.inlines(n)
            }
            4 => {
                let hashes = "#".repeat(1 + self.r(3));
                let n = 1 + self.r(2);
                format!("{hashes} {}", self.inlines(n))
            }
            5 => self.code(),
            6..=9 => self.list(depth),
            10..=12 => self.quote(depth),
            13..=15 => self.html(depth),
            16 | 17 => self.misc(),
            18 if self.r(3) == 0 => {
                let t = self.tok();
                format!("    {t}\n    {t}x")
            }
            18 => format!("{}  \n{}", self.inlines(1), self.inlines(1)),
            19 => format!("{}\n{}", self.inlines(1), self.inlines(1)),
            20 => format!("{}\n===", self.inlines(1)),
            _ => {
                let n = 1 + self.r(2);
                self.inlines(n)
            }
        }
    }
}

fn fuzz_source(index: usize) -> String {
    let mut g = Gen {
        seed: 0x9e37_79b9_7f4a_7c15 ^ (index as u64).wrapping_mul(0x2545_f491_4f6c_dd1d),
        n: 0,
    };
    for _ in 0..4 {
        next(&mut g.seed);
    }
    let blocks: Vec<String> = (0..1 + g.r(4)).map(|_| g.block(0)).collect();
    let mut source = blocks.join(if g.r(5) == 0 { "\n" } else { "\n\n" });
    if g.r(6) == 0 {
        source = format!("★ Insight ─────\n\n{source}");
    }
    source.push_str(&format!("\n\nWit{index:05}Ready"));
    if g.r(8) == 0 {
        source = source.replace('\n', "\r\n");
    }
    source
}

#[derive(Default)]
struct Stats {
    docs: usize,
    unmounted: usize,
    tokens: usize,
    token_missing: usize,
    selection_mismatch: usize,
    declined: usize,
    captured: usize,
    nopaint: usize,
    jump_checked: usize,
    jump_painted: usize,
    jump_declined: usize,
    failures: Vec<String>,
}

type Cells = Vec<(nsh_core::NodeId, MountedCitationTexts)>;

fn read_cells(screen: &nsh_testing::Screen) -> Cells {
    screen
        .layout_nodes()
        .into_iter()
        .filter_map(|node| {
            (!node.hidden && node.test_id.as_deref() == Some("assistant-citation-source"))
                .then(|| (node.id, MountedCitationTexts::within(screen, node.id)))
        })
        .collect()
}

fn send_selection_to(app: &mut Headless, id: nsh_core::NodeId, event: &MountedSelection) {
    use nsh_core::PayloadValue;
    app.engine().control().dispatch_event(
        id,
        EventKind::SelectionChange,
        EventPayload::Map(vec![
            ("text", PayloadValue::Str(event.text.clone())),
            ("selectionRuns", PayloadValue::Str(event.runs.clone())),
            (
                "start",
                PayloadValue::Number(f64::from(event.start.unwrap())),
            ),
        ]),
    );
    assert!(app.settle(), "selection event did not settle");
}

type Baseline = Vec<Vec<Vec<Option<nsh_core::Color>>>>;

fn baseline_of(cells: &Cells) -> Baseline {
    cells
        .iter()
        .map(|(_, texts)| texts.0.iter().map(backgrounds).collect())
        .collect()
}

// (cell, run, offsets)
fn run_deltas(app: &Headless, baseline: &Baseline) -> Option<Vec<(usize, usize, Vec<u32>)>> {
    let now = read_cells(app.screen());
    if now.len() != baseline.len() {
        return None;
    }
    let mut out = Vec::new();
    for (cell, (_, texts)) in now.iter().enumerate() {
        if texts.len() != baseline[cell].len() {
            return None;
        }
        for (index, (prior, text)) in baseline[cell].iter().zip(&texts.0).enumerate() {
            let current = backgrounds(text);
            let changed: Vec<u32> = prior
                .iter()
                .zip(&current)
                .enumerate()
                .filter_map(|(offset, (old, new))| (old != new).then_some(offset as u32))
                .collect();
            if !changed.is_empty() {
                out.push((cell, index, changed));
            }
        }
    }
    Some(out)
}

fn frames_until_painted(
    app: &mut Headless,
    baseline: &Baseline,
) -> Option<Vec<(usize, usize, Vec<u32>)>> {
    for _ in 0..24 {
        if let Some(deltas) = run_deltas(app, baseline)
            && !deltas.is_empty()
        {
            let _ = app.next_frame(std::time::Duration::from_millis(16));
            return run_deltas(app, baseline);
        }
        let _ = app.next_frame(std::time::Duration::from_millis(16));
    }
    run_deltas(app, baseline)
}

fn describe(cells: &Cells, deltas: &[(usize, usize, Vec<u32>)]) -> String {
    deltas
        .iter()
        .map(|(cell, index, offsets)| {
            let content = cells[*cell].1.content(*index);
            let text: Vec<u16> = content.encode_utf16().collect();
            let painted: Vec<u16> = offsets.iter().map(|&o| text[o as usize]).collect();
            format!(
                "cell{cell}/run{index}[{}..{}]={:?} in {:?}",
                offsets.first().unwrap(),
                offsets.last().unwrap() + 1,
                String::from_utf16_lossy(&painted),
                content
            )
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

fn fuzz_source_check(
    app: &mut Headless,
    driver: &Mutex<Driver>,
    index: usize,
    source: String,
    stats: &mut Stats,
    js_per_token: usize,
    jump_phase: bool,
) {
    stats.docs += 1;
    replace(app, driver, source.clone());
    let witness = format!("Wit{index:05}Ready");
    if app
        .wait_until(
            "witness",
            std::time::Duration::from_millis(1500),
            |screen| {
                screen.layout_nodes().iter().any(|node| {
                    !node.hidden
                        && node
                            .text
                            .as_ref()
                            .is_some_and(|run| run.text.text.contains(&witness))
                })
            },
        )
        .is_err()
    {
        stats.unmounted += 1;
        return;
    }
    let _ = app.settle();
    let cells = read_cells(app.screen());
    let baseline = baseline_of(&cells);
    let mut parsed = parse_chat_markdown(&source, false, true, &Default::default());
    MarkdownLinkPlugin {
        context: citation_link_context(),
    }
    .decorate_document(&mut parsed);
    let rendered = parsed.plain_text();
    let mut seed = 0x1234_5678_9abc_def0_u64 ^ index as u64;
    for tok in scan_tokens(&source) {
        stats.tokens += 1;
        let hits: Vec<(usize, usize, usize)> = cells
            .iter()
            .enumerate()
            .flat_map(|(c, (_, texts))| {
                (0..texts.len())
                    .flat_map(|i| {
                        texts
                            .content(i)
                            .match_indices(tok.text.as_str())
                            .map(move |(b, _)| (c, i, b))
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        if hits.len() != 1 || rendered.matches(&tok.text).count() != 1 {
            stats.token_missing += 1;
            continue;
        }
        let (cell, run, byte) = hits[0];
        let (source_id, mounted) = (&cells[cell].0, &cells[cell].1);
        let mut js: Vec<usize> = (0..4).collect();
        while js.len() > js_per_token {
            js.remove(next(&mut seed) % js.len());
        }
        for j in js {
            let content = mounted.content(run);
            let unit_start = byte + 4 + j * tok.unit.len();
            let unit_end = unit_start + tok.unit.len();
            let range =
                utf16_len(&content[..unit_start]) as u32..utf16_len(&content[..unit_end]) as u32;
            let mut model = SelectionModel::default();
            assert!(model.select_range(
                mounted,
                TextPosition::new(run, range.start),
                TextPosition::new(run, range.end)
            ));
            let event = mounted_event(&model, mounted);
            if event.text != tok.unit {
                stats.selection_mismatch += 1;
                continue;
            }
            // clear any previous mark
            let _ = app.press_key("f8");
            send_selection_to(app, *source_id, &event);
            if !app.screen().matches(CITE).unwrap() {
                stats.declined += 1;
            } else {
                stats.captured += 1;
                app.press(CITE).unwrap();
                let saved = driver.lock().unwrap().captured.take();
                let Some(saved) = saved else {
                    stats.failures.push(format!("NOCAPTURE-AFTER-CITE doc {index} tok {} j {j} start {:?}\n  src={source:?}", tok.text, event.start));
                    continue;
                };
                let want_prefix = format!("n{:03}{}", tok.id, tok.unit.repeat(j));
                let want_suffix = tok.unit.repeat(3 - j);
                if saved.text != event.text
                    || !saved.prefix.ends_with(&want_prefix)
                    || !saved.suffix.starts_with(&want_suffix)
                {
                    stats.failures.push(format!(
                        "WRONG-CAPTURE doc {index} tok {} j {j} mounted start {:?}\n  saved=({:?}, {}..{}, prefix={:?}, suffix={:?})\n  src={source:?}\n  mounted={:?}",
                        tok.text, event.start, saved.text, saved.start, saved.end, saved.prefix, saved.suffix,
                        mounted.0.iter().map(|t| t.text.text.clone()).collect::<Vec<_>>()
                    ));
                }
                match frames_until_painted(app, &baseline) {
                    None => stats.failures.push(format!(
                        "RUN-STRUCTURE-CHANGED doc {index} tok {}\n  src={source:?}",
                        tok.text
                    )),
                    Some(deltas) if deltas.is_empty() => {
                        stats.nopaint += 1;
                        stats.failures.push(format!(
                            "NOPAINT-AFTER-CITE doc {index} tok {} j {j}\n  src={source:?}",
                            tok.text
                        ));
                    }
                    Some(deltas) => {
                        let expected = vec![(cell, run, range.clone().collect::<Vec<u32>>())];
                        if deltas != expected {
                            stats.failures.push(format!(
                                "WRONG-PAINT(after cite) doc {index} tok {} j {j} start {:?}\n  expected cell{cell}/run{run}[{}..{}]\n  painted {}\n  src={source:?}",
                                tok.text, event.start, range.start, range.end, describe(&cells, &deltas)
                            ));
                        }
                    }
                }
            }
            if jump_phase {
                stats.jump_checked += 1;
                let from = utf16_len(
                    &rendered[..rendered.find(&tok.text).unwrap() + 4 + j * tok.unit.len()],
                );
                let to = from + utf16_len(tok.unit);
                let Some(selector) = create_assistant_text_selector(&rendered, from, to) else {
                    continue;
                };
                driver.lock().unwrap().saved_jump = Some(AssistantCitation {
                    version: 1,
                    environment_id: EnvironmentId("env".into()),
                    thread_id: ThreadId("thread".into()),
                    message_id: MessageId("assistant-message".into()),
                    text: selector.text,
                    comment: None,
                    start: selector.start as u64,
                    end: selector.end as u64,
                    prefix: selector.prefix,
                    suffix: selector.suffix,
                });
                let _ = app.press_key("f8");
                let _ = app.press_key("f10");
                match frames_until_painted(app, &baseline) {
                    None => stats.failures.push(format!(
                        "JUMP-RUN-STRUCTURE-CHANGED doc {index} tok {}\n  src={source:?}",
                        tok.text
                    )),
                    Some(deltas) if deltas.is_empty() => stats.jump_declined += 1,
                    Some(deltas) => {
                        stats.jump_painted += 1;
                        let expected = vec![(cell, run, range.clone().collect::<Vec<u32>>())];
                        if deltas != expected {
                            stats.failures.push(format!(
                                "WRONG-JUMP-PAINT doc {index} tok {} j {j}\n  expected cell{cell}/run{run}[{}..{}]\n  painted {}\n  src={source:?}\n  canonical={rendered:?}",
                                tok.text, range.start, range.end, describe(&cells, &deltas)
                            ));
                        }
                    }
                }
            }
        }
    }
}

fn report(stats: &Stats) {
    eprintln!(
        "R6FUZZ docs={} unmounted={} tokens={} token_skipped={} selection_mismatch={} declined={} captured={} nopaint={} jump_checked={} jump_painted={} jump_declined={} failures={}",
        stats.docs,
        stats.unmounted,
        stats.tokens,
        stats.token_missing,
        stats.selection_mismatch,
        stats.declined,
        stats.captured,
        stats.nopaint,
        stats.jump_checked,
        stats.jump_painted,
        stats.jump_declined,
        stats.failures.len()
    );
    for failure in stats.failures.iter().take(40) {
        eprintln!("R6FAIL {failure}");
    }
}

#[test]
fn citation_generated_adversarial_offsets() {
    let (mut app, driver) = start_app();
    let mut stats = Stats::default();
    for index in 0..256 {
        fuzz_source_check(
            &mut app,
            &driver,
            index,
            fuzz_source(index),
            &mut stats,
            1,
            true,
        );
    }
    report(&stats);
    assert!(
        stats.failures.is_empty(),
        "{} failures",
        stats.failures.len()
    );
    assert_eq!((stats.docs, stats.unmounted), (256, 0));
    assert_eq!(
        (
            stats.tokens,
            stats.token_missing,
            stats.selection_mismatch,
            stats.declined,
            stats.captured,
            stats.jump_checked,
            stats.jump_painted,
            stats.jump_declined
        ),
        (2329, 130, 0, 156, 2043, 2199, 2033, 166)
    );
}

fn start_app() -> (Headless, Arc<Mutex<Driver>>) {
    let (mut app, driver) = start("Loading fuzz.".into());
    app.wait_for("Loading fuzz.").unwrap();
    (app, driver)
}

// Hand-written shapes: every source holds `nNNN`+4 units tokens (see scan_tokens).
const R6_HAND: &[&str] = &[
    // consecutive chips
    "Use `a/n001aaaa.rs``b/n002aaaa.rs` then n003aaaa",
    "`a/n001aaaa.rs` `b/n002aaaa.rs` `c/n003aaaa.rs`\n\nn004aaaa n005aaaa",
    "n001aaaa `a/n002aaaa.rs`\n\nn003aaaa `b/n004aaaa.rs`\n\nn005aaaa",
    // chip at block end / start with trailing text
    "- n001aaaa `a/n002aaaa.rs`\n- n003aaaa `b/n004aaaa.rs`\n- n005aaaa",
    "> n001aaaa `a/n002aaaa.rs`\n>\n> `b/n003aaaa.rs` n004aaaa",
    "# n001aaaa `a/n002aaaa.rs`\nn003aaaa `b/n004aaaa.rs`",
    // zero-width / combining adjacent to chips
    "\u{200b}`a/n001aaaa.rs`\n\nn002aaaa",
    "\u{0301}`a/n001aaaa.rs`\n\nn002aaaa",
    "`a/n001aaaa.rs`\u{200b}\n\nn002aaaa",
    "&nbsp;`a/n001aaaa.rs`\n\nn002aaaa",
    "\u{200b} `a/n001aaaa.rs`\n\nn002aaaa",
    "- \u{200b}`a/n001aaaa.rs`\n- n002aaaa",
    "> &#8203;`a/n001aaaa.rs`\n>\n> n002aaaa",
    "# \u{0301}`a/n001aaaa.rs`\nn002aaaa",
    // empty/whitespace blocks between non-empty ones
    "n001aaaa\n\n&nbsp;\n\nn002aaaa",
    "n001aaaa\n\n\u{200b}\n\nn002aaaa",
    "n001aaaa\n\n<p>&nbsp;</p>\n\nn002aaaa",
    "n001aaaa\n\n<p></p>\n\nn002aaaa",
    "n001aaaa\n\n<div></div>\n\nn002aaaa",
    "n001aaaa\n\n<!-- c -->\n\nn002aaaa",
    "n001aaaa\n\n\\\n\nn002aaaa",
    "n001aaaa\n\n<br>\n\nn002aaaa",
    "> n001aaaa\n>\n> &nbsp;\n>\n> n002aaaa",
    "- n001aaaa\n- &nbsp;\n- n002aaaa",
    // nested quotes in lists in quotes
    "> - > - n001aaaa\n>   > - n002aaaa\n> - n003aaaa",
    "> 1. > n001aaaa\n>    >\n>    > n002aaaa\n> 2. n003aaaa",
    "- > - > n001aaaa\n  >\n  > n002aaaa\n- n003aaaa",
    "> > > n001aaaa\n> > >\n> > > n002aaaa\n> >\n> > n003aaaa\n>\n> n004aaaa",
    // breaks
    "n001aaaa  \nn002aaaa\\\nn003aaaa\nn004aaaa<br>n005aaaa",
    "n001aaaa\n\n* * *\n\nn002aaaa",
    "- n001aaaa  \n  n002aaaa\n- n003aaaa\\\n  n004aaaa",
    "> n001aaaa  \n> n002aaaa\n>\n> n003aaaa",
    // trailing space/tab
    "n001aaaa   \n\nn002aaaa\t\n\nn003aaaa \t \n\nn004aaaa",
    "- n001aaaa \t\n- n002aaaa\t\n",
    "<p>n001aaaa   </p>\n<p>   n002aaaa</p><p>\tn003aaaa\t</p>",
    // html whitespace
    "<p>\n  n001aaaa\n  <b>n002aaaa</b>\n   n003aaaa\n</p>",
    "<div>\n  n001aaaa\n</div>\n<div>n002aaaa  n003aaaa</div>",
    "<ul>\n  <li>n001aaaa</li>\n  <li>n002aaaa  <code>a/n003aaaa.rs</code></li>\n</ul>",
    "<p>n001aaaa&nbsp;&nbsp;n002aaaa</p>",
    "<p>n001aaaa <br> n002aaaa <br/>n003aaaa</p>",
    "<pre>\nn001aaaa\n\nn002aaaa\n</pre>\n\nn003aaaa",
    "<pre>n001aaaa\n</pre>\n\nn002aaaa",
    // entities
    "n001aaaa &amp; n002aaaa &lt;tag&gt; n003aaaa &#x41; n004aaaa &copy; n005aaaa &nbsp; n006aaaa",
    "&amp;`a/n001aaaa.rs`&amp; n002aaaa",
    "&lt;`a/n001aaaa.rs`&gt;\n\nn002aaaa",
    // links with text != url
    "[n001aaaa](#a) [n002aaaa](mailto:x@y.z) [`n003aaaa`](#b)",
    "[n001aaaa **n002aaaa**](#a) n003aaaa",
    "[a/n001aaaa.rs](#frag) n002aaaa [mail](mailto:n003aaaa@x.y) n004aaaa",
    "[](#a)n001aaaa\n\n[ ](#a)n002aaaa",
    "n001aaaa [ ](#a) n002aaaa",
    // code
    "```\n\nn001aaaa\n```\n\nn002aaaa",
    "- ```\n  \n  n001aaaa\n  ```\n- n002aaaa",
    "> ```\n> n001aaaa\n> ```\n>\n> n002aaaa",
    "```txt\nn001aaaa   \n```\n\nn002aaaa",
    "```txt\n\tn001aaaa\n```\n\nn002aaaa",
    "n001aaaa\n\n```js title=\"x.js\"\nn002aaaa\n```\n\nn003aaaa",
    "1. n001aaaa\n\n   ```\n   n002aaaa\n   ```\n\n   n003aaaa\n2. n004aaaa",
    "```\nn001aaaa\n\n\nn002aaaa\n```\n\nn003aaaa",
    // list markers
    "1) n001aaaa\n2) n002aaaa",
    "- [x] n001aaaa\n- [ ] n002aaaa\n- [X] n003aaaa",
    "0. n001aaaa\n1. n002aaaa",
    "10. n001aaaa\n11. n002aaaa\n12. n003aaaa",
    "- n001aaaa\n  - n002aaaa\n    - n003aaaa\n      - n004aaaa\n        - n005aaaa",
    "1. n001aaaa\n   1. n002aaaa\n      1. n003aaaa\n2. n004aaaa",
    // headings
    "# n001aaaa\n## n002aaaa\n### n003aaaa\n\nn004aaaa",
    "n001aaaa\n===\n\nn002aaaa\n---\n\nn003aaaa",
    "# `a/n001aaaa.rs` n002aaaa #\n\nn003aaaa",
    // alert
    "> [!NOTE]\n> n001aaaa\n>\n> n002aaaa\n\n> [!WARNING]\n> n003aaaa",
    "> [!TIP]\n> `a/n001aaaa.rs`\n> n002aaaa",
    // soft breaks with chips
    "n001aaaa\n`a/n002aaaa.rs`\nn003aaaa\n`b/n004aaaa.rs`\nn005aaaa",
    // unicode oddities
    "n001aaaa\u{2028}n002aaaa\u{2029}n003aaaa",
    "n001aaaa\u{00ad}n002aaaa\u{feff}n003aaaa",
    "n001aaaa\u{202e}n002aaaa\u{202c}n003aaaa",
    "n001aaaa\u{0085}n002aaaa\u{000b}n003aaaa\u{000c}n004aaaa",
    "n001aaaa\u{200d}n002aaaa\u{200c}n003aaaa",
    "\u{feff}n001aaaa\n\nn002aaaa",
    "\u{200b}\n\nn001aaaa",
    "\u{0301}\n\nn001aaaa\n\nn002aaaa",
    // tabs
    "\tn001aaaa\n\nn002aaaa",
    "n001aaaa\t\tn002aaaa\n\n\tn003aaaa",
];

#[test]
fn citation_hand_shapes_preserve_mounted_occurrences() {
    let (mut app, driver) = start_app();
    let mut stats = Stats::default();
    for (index, &source) in R6_HAND.iter().enumerate() {
        let index = 8000 + index;
        let source = format!("{source}\n\nWit{index:05}Ready");
        fuzz_source_check(&mut app, &driver, index, source, &mut stats, 4, true);
    }
    report(&stats);
    assert!(
        stats.failures.is_empty(),
        "{} failures",
        stats.failures.len()
    );
    assert_eq!((stats.docs, stats.unmounted), (80, 0));
    assert_eq!(
        (
            stats.tokens,
            stats.token_missing,
            stats.selection_mismatch,
            stats.declined,
            stats.captured,
            stats.jump_checked,
            stats.jump_painted,
            stats.jump_declined
        ),
        (226, 9, 0, 24, 844, 868, 844, 24)
    );
}

const EMPTY_HTML_LIST: &str = "<ul></ul><p>Witness aaaa</p>";

const R6_PRIOR: &[&str] = &[
    "See <t3-thread://v1/abc>: `a/ab.rs` or `b/ab.rs`.",
    "See [t3-thread://v1/abc](t3-thread://v1/abc): `a/ab.rs` or `b/ab.rs`.",
    "See <https://app.t3.codes/threads/env/abc>: `a/ab.rs` or `b/ab.rs`.",
    "See [short](t3-thread://v1/other-thread): `a/sixteen_chars.rs` or `b/sixteen_chars.rs`.",
    "> Note[^1] aaa\n>\n> [^1]: body",
    "> Note[^1][^2] foo foo\n>\n> [^1]: first\n> [^2]: second",
    "> Header\n>\n> ![](http://127.0.0.1:9/a.png)\n>\n> aa",
    "Header\n\n<img src=\"http://127.0.0.1:9/a.png\">\n\naa",
    "> A\n>\n> ![](http://127.0.0.1:9/a.png)\n>\n> B\n>\n> ![](http://127.0.0.1:9/b.png)\n>\n> C\n>\n> ![](http://127.0.0.1:9/c.png)\n>\n> D\n>\n> ![](http://127.0.0.1:9/d.png)\n>\n> foo foo",
    "Check ![](local.png): `a/seventeen_char.rs` or `b/seventeen_char.rs`.",
    "Header ![alt](http://127.0.0.1:9/a.png) aaaa",
    "> Header\n>\n> >\n>\n> aa",
    "Header\n\n> [!NOTE]\n\naa",
    "-\n- aa",
    "> Header\n>\n> >\n>\n> >\n>\n> >\n>\n> >\n>\n> foo foo",
    "> | a |\n> | - |\n> | `src/a.rs` |\n>\n> Witness aaaa",
    "- | a |\n  | - |\n  | `src/a.rs` |\n\n  Witness aaaa",
    "Header\n\n---\n\naa",
    "Header\n\n---\n\n---\n\n---\n\n---\n\nfoo foo",
    "Check $x + 1$: `a/barbaz.rs` or `b/barbaz.rs`.",
    "$$\na\n$$\n\nhello hello",
    "Header\n\n```txt\nline\n\n```\n\nWitness aa",
    "Witness \u{fffc}aa",
    "#\nWitness aaaa",
    "#\n#\nWitness foo foo",
    "<ul></ul><p>Witness aaaa</p>",
    "<ul><li></li><li>aa</li></ul>",
];

fn exhaustive_check(
    app: &mut Headless,
    driver: &Mutex<Driver>,
    index: usize,
    source: String,
    stats: &mut Stats,
) {
    stats.docs += 1;
    replace(app, driver, source.clone());
    let witness = format!("Wit{index:05}Ready");
    if app
        .wait_until(
            "witness",
            std::time::Duration::from_millis(1500),
            |screen| {
                screen.layout_nodes().iter().any(|node| {
                    !node.hidden
                        && node
                            .text
                            .as_ref()
                            .is_some_and(|run| run.text.text.contains(&witness))
                })
            },
        )
        .is_err()
    {
        stats.unmounted += 1;
        eprintln!("R6EXH-UNMOUNTED {source:?}");
        return;
    }
    let _ = app.settle();
    let cells = read_cells(app.screen());
    let baseline = baseline_of(&cells);
    let (mut cites, mut declines) = (0, 0);
    for (cell, (source_id, mounted)) in cells.iter().enumerate() {
        for run in 0..mounted.len() {
            let content = mounted.content(run).to_owned();
            for (byte, ch) in content.char_indices() {
                if ch.is_whitespace() || ch == '\u{fffc}' {
                    continue;
                }
                let start16 = utf16_len(&content[..byte]) as u32;
                let end16 = start16 + ch.len_utf16() as u32;
                let mut model = SelectionModel::default();
                if !model.select_range(
                    mounted,
                    TextPosition::new(run, start16),
                    TextPosition::new(run, end16),
                ) {
                    continue;
                }
                let event = mounted_event(&model, mounted);
                if event.text != ch.to_string() {
                    continue;
                }
                let _ = app.press_key("f8");
                send_selection_to(app, *source_id, &event);
                if !app.screen().matches(CITE).unwrap() {
                    declines += 1;
                    stats.declined += 1;
                    continue;
                }
                cites += 1;
                stats.captured += 1;
                app.press(CITE).unwrap();
                let saved = driver.lock().unwrap().captured.take();
                let Some(saved) = saved else {
                    stats.failures.push(format!(
                        "NOCAPTURE {source:?} cell{cell}/run{run}@{start16}"
                    ));
                    continue;
                };
                let expected = vec![(cell, run, (start16..end16).collect::<Vec<u32>>())];
                match frames_until_painted(app, &baseline) {
                    Some(d) if d == expected && saved.text == event.text => {}
                    Some(d) if d.is_empty() => stats.failures.push(format!("NOPAINT {source:?} cell{cell}/run{run}@{start16} char {ch:?}")),
                    other => stats.failures.push(format!(
                        "WRONG {source:?} cell{cell}/run{run}@{start16} char {ch:?} saved={:?} start={:?} painted={}",
                        saved.text, event.start,
                        other.map_or("structure-changed".into(), |d| describe(&cells, &d))
                    )),
                }
            }
        }
    }
    assert!(cites + declines > 0, "{source:?}");
}

#[test]
fn citation_prior_probes_exhaustive() {
    let (mut app, driver) = start_app();
    let mut stats = Stats::default();
    let mut all: Vec<String> = R6_PRIOR.iter().map(|s| (*s).to_owned()).collect();
    all.extend(R21_PROBES.iter().chain(R22_PROBES).map(|p| p.0.to_owned()));
    all.push(EMPTY_HTML_LIST.to_owned());
    for (i, s) in all.iter().enumerate() {
        exhaustive_check(
            &mut app,
            &driver,
            9000 + i,
            format!("{s}\n\nWit{:05}Ready", 9000 + i),
            &mut stats,
        );
    }
    report(&stats);
    assert_eq!((stats.docs, stats.unmounted), (47, 0));
    assert_eq!(
        (
            stats.tokens,
            stats.token_missing,
            stats.selection_mismatch,
            stats.declined,
            stats.captured,
            stats.jump_checked,
            stats.jump_painted,
            stats.jump_declined
        ),
        (0, 0, 0, 85, 1253, 0, 0, 0)
    );
    assert!(
        stats.failures.is_empty(),
        "{} failures",
        stats.failures.len()
    );
}

#[test]
fn citation_lifts_shape_declines_when_the_mounted_text_has_a_source() {
    let (mut app, driver) = start_app();
    let cases = [
        ("> Header\n>\n> ---\n>\n> aa aa", "aa aa", "aa", 1),
        (
            "Check $x + 1$: `a/barbaz.rs` or `b/barbaz.rs`.",
            "Check",
            "x + 1",
            0,
        ),
        (
            "Check $x + 1$: `a/barbaz.rs` or `b/barbaz.rs`.",
            "Check",
            "barbaz.rs",
            1,
        ),
        (
            "> $$\n> a + b\n> $$\n>\n> hello hello",
            "hello hello",
            "hello",
            1,
        ),
        (
            "> $$\n> a + b\n> $$\n>\n> hello hello",
            "hello hello",
            "a + b",
            0,
        ),
        (
            "<details open><summary>Header</summary>\n\nHidden body\n</details>",
            "Hidden body",
            "Hidden body",
            0,
        ),
        (
            "Visit [OpenAI](https://example.test) today.",
            "Visit",
            "penAI",
            0,
        ),
        (
            "See [the guide](/repo/docs/guide.md) here.",
            "See",
            "the guide",
            0,
        ),
        (
            "See [the guide](/repo/docs/guide.md) here.",
            "See",
            "guide.md",
            0,
        ),
        ("`src/main.rs`", "main.rs", "main.rs", 0),
        ("> <mark>repeat repeat</mark>", "repeat repeat", "repeat", 1),
        ("<ul></ul><p>Witness aaaa</p>", "Witness", "aaaa", 0),
    ];
    let mut captures = 0;
    for (source, witness, needle, occurrence) in cases {
        let case = Case {
            source: source.into(),
            witness: witness.into(),
            needle,
            occurrence,
            fragment: 0..needle.len(),
        };
        replace(&mut app, &driver, case.source.clone());
        assert!(audit(&mut app, &driver, &case, false), "{source:?}");
        captures += 1;
    }
    assert_eq!(captures, 12);
}

#[test]
fn citation_projects_across_stacked_list_markers_and_paints_the_selected_runs() {
    let source = "> - > - first token\n>   > - second token\n> - third token";
    let (mut app, driver) = start(source.into());
    wait_for_witness(&mut app, "third token");
    let cells = read_cells(app.screen());
    assert_eq!(cells.len(), 1);
    let (id, texts) = &cells[0];
    let baseline = baseline_of(&cells);
    let mut model = SelectionModel::default();
    model.select_all(texts);
    let event = mounted_event(&model, texts);
    assert!(event.text.contains("◦\n•"), "{:?}", event.text);
    send_selection_to(&mut app, *id, &event);
    app.press(CITE).unwrap();
    let citation = driver.lock().unwrap().captured.take().unwrap();
    assert_eq!(citation.text, "first token\nsecond token\nthird token");
    let deltas = frames_until_painted(&mut app, &baseline).unwrap();
    let expected: Vec<_> = (0..texts.len())
        .filter_map(|index| {
            let content = texts.content(index);
            content
                .ends_with("token")
                .then(|| (0, index, (0..utf16_len(content) as u32).collect::<Vec<_>>()))
        })
        .collect();
    assert_eq!(deltas, expected);
}

#[test]
fn citation_saved_ranges_decline_when_only_part_of_the_source_can_paint() {
    let source = "> ```txt\n> code content\n> ```\n>\n> Visible witness";
    let (mut app, driver) = start(source.into());
    wait_for_witness(&mut app, "Visible witness");
    let plain = parse_chat_markdown(source, false, true, &Default::default()).plain_text();
    let selector = create_assistant_text_selector(&plain, 0, utf16_len(&plain)).unwrap();
    driver.lock().unwrap().saved_jump = Some(AssistantCitation {
        version: 1,
        environment_id: EnvironmentId("env".into()),
        thread_id: ThreadId("thread".into()),
        message_id: MessageId("assistant-message".into()),
        text: selector.text,
        comment: None,
        start: selector.start as u64,
        end: selector.end as u64,
        prefix: selector.prefix,
        suffix: selector.suffix,
    });
    let baseline = baseline_of(&read_cells(app.screen()));
    app.press_key("f10").unwrap();
    assert_eq!(frames_until_painted(&mut app, &baseline), Some(Vec::new()));
}

const CHANGED_QUOTE: &str = "The quoted text has changed";

fn jump_to_quote(app: &mut Headless, driver: &Mutex<Driver>, canonical: &str, quote: &str) {
    driver.lock().unwrap().saved_jump = Some(saved_quote(canonical, quote));
    app.press_key("f10").unwrap();
}

fn saved_quote(canonical: &str, quote: &str) -> AssistantCitation {
    let byte = canonical.find(quote).expect("quote in source");
    let start = utf16_len(&canonical[..byte]);
    let selector = create_assistant_text_selector(canonical, start, start + utf16_len(quote))
        .expect("saved selector");
    AssistantCitation {
        version: 1,
        environment_id: EnvironmentId("env".into()),
        thread_id: ThreadId("thread".into()),
        message_id: MessageId("assistant-message".into()),
        text: selector.text,
        comment: None,
        start: selector.start as u64,
        end: selector.end as u64,
        prefix: selector.prefix,
        suffix: selector.suffix,
    }
}

fn changed_quote_count(app: &Headless) -> usize {
    app.screen()
        .layout_nodes()
        .iter()
        .filter(|node| {
            !node.hidden
                && node
                    .text
                    .as_ref()
                    .is_some_and(|run| run.text.text == CHANGED_QUOTE)
        })
        .count()
}

#[test]
fn citation_saved_jumps_report_unhighlightable_quotes() {
    let cases = [
        (
            "top-level code",
            "Before witness\n\n```txt\ncode content\n```",
            "code content",
        ),
        (
            "top-level table",
            "Before witness\n\n| Key | Value |\n| --- | --- |\n| needle | cell |",
            "needle",
        ),
        (
            "nested code",
            "> Before witness\n>\n> ```txt\n> code content\n> ```",
            "code content",
        ),
        (
            "closed details",
            "<details><summary>Before witness</summary>\n\nHidden quote\n\n</details>",
            "Hidden quote",
        ),
        (
            "renamed thread",
            "Before witness [short](t3-thread://v1/other-thread) then text.",
            "short",
        ),
        (
            "image fallback",
            "Before witness ![image alt](unavailable.png) then text.",
            "image alt",
        ),
        (
            "literal object replacement",
            "Before witness literal \u{fffc} quote.",
            "literal \u{fffc} quote",
        ),
        (
            "corpus sample",
            "> Before witness\n>\n> <pre>n001aaaa</pre>",
            "aaaa",
        ),
    ];
    let mut silent = Vec::new();
    for (label, source, quote) in cases {
        let (mut app, driver) = start(source.into());
        wait_for_witness(&mut app, "Before witness");
        assert_eq!(changed_quote_count(&app), 0);
        let baseline = baseline_of(&read_cells(app.screen()));
        let canonical = parse_chat_markdown(source, false, true, &Default::default()).plain_text();
        jump_to_quote(&mut app, &driver, &canonical, quote);
        assert_eq!(
            frames_until_painted(&mut app, &baseline),
            Some(Vec::new()),
            "{label}"
        );
        let warnings = changed_quote_count(&app);
        if warnings != 1 {
            silent.push((label, warnings));
        }
    }
    assert!(silent.is_empty(), "{silent:?}");
}

#[test]
fn citation_outer_drag_declines_when_it_skips_an_inline_attachment() {
    let (mut app, driver) = start_app();
    let cases = [
        (
            "See <t3-thread://v1/other-thread> now WitnessDone",
            "See  now WitnessDone",
        ),
        (
            "See [ ](t3-thread://v1/other-thread) now WitnessDone",
            "See  now WitnessDone",
        ),
        (
            "Check ![](unavailable.png) now WitnessDone",
            "Check  now WitnessDone",
        ),
    ];
    let mut invalid = Vec::new();
    for (markdown, selected) in cases {
        replace(&mut app, &driver, markdown.into());
        wait_for_witness(&mut app, "WitnessDone");
        let cells = read_cells(app.screen());
        let (id, texts) = &cells[0];
        let outer = (0..texts.len())
            .find(|&i| texts.content(i).contains("WitnessDone"))
            .unwrap();
        assert!(texts.content(outer).contains('\u{fffc}'));
        let mut model = SelectionModel::default();
        assert!(model.select_range(
            texts,
            TextPosition::new(outer, 0),
            TextPosition::new(outer, utf16_len(texts.content(outer)) as u32)
        ));
        let event = mounted_event(&model, texts);
        assert_eq!(event.text, selected);
        send_selection_to(&mut app, *id, &event);
        if app.screen().matches(CITE).unwrap() {
            app.press(CITE).unwrap();
            let saved = driver.lock().unwrap().captured.take().unwrap();
            invalid.push((markdown, event.text, saved.text));
        }
        model.select_all(texts);
        send_selection_to(&mut app, *id, &mounted_event(&model, texts));
        assert!(!app.screen().matches(CITE).unwrap(), "{markdown}");
    }
    assert!(invalid.is_empty(), "{invalid:?}");
}

#[test]
fn citation_select_all_projects_a_descriptive_file_link_and_its_chip() {
    let (mut app, driver) = start("See [the guide](/repo/docs/guide.md) here.".into());
    wait_for_witness(&mut app, "guide.md");
    let cells = read_cells(app.screen());
    let (id, texts) = &cells[0];
    let baseline = baseline_of(&cells);
    let mut model = SelectionModel::default();
    model.select_all(texts);
    send_selection_to(&mut app, *id, &mounted_event(&model, texts));
    app.press(CITE).unwrap();
    let saved = driver.lock().unwrap().captured.take().unwrap();
    assert_eq!(saved.text, "See the guide guide.md here.");
    let delta = frames_until_painted(&mut app, &baseline).unwrap();
    assert_eq!(changed_quote_count(&app), 0);
    assert!(!delta.is_empty());
    assert!(describe(&cells, &delta).contains("guide.md"));
}

#[test]
fn citation_select_all_ending_in_a_no_break_space_paints_its_own_cell() {
    // Round 8, R33: the first paragraph ends in a no-break space that JavaScript collapses with the
    // blank line after it; the saved quote used to resolve across the seam, paint nothing and warn.
    let (mut app, driver) = start("Lead words here&nbsp;\n\nWitness".into());
    wait_for_witness(&mut app, "Witness");
    let cells = read_cells(app.screen());
    let (id, texts) = &cells[0];
    let baseline = baseline_of(&cells);
    let mut model = SelectionModel::default();
    model.select_range(texts, TextPosition::new(0, 0), TextPosition::new(0, 16));
    send_selection_to(&mut app, *id, &mounted_event(&model, texts));
    app.press(CITE).unwrap();
    let saved = driver.lock().unwrap().captured.take().unwrap();
    assert_eq!(saved.text, "Lead words here\u{a0}");
    assert_eq!(
        frames_until_painted(&mut app, &baseline),
        Some(vec![(0, 0, (0..16).collect())])
    );
    assert_eq!(changed_quote_count(&app), 0);
}

#[test]
fn citation_uses_the_same_nested_table_budget_as_the_mounted_cell() {
    use crate::screens::thread::markdown::rich::MAX_UI_TABLE_COLUMNS;

    let cols = MAX_UI_TABLE_COLUMNS + 1;
    let header = "| Head ".repeat(cols) + "|";
    let separators = "| --- ".repeat(cols) + "|";
    let body = "| body ".repeat(cols) + "|";
    let markdown = format!("> {header}\n> {separators}\n> {body}\n>\n> Visible witness");
    let (mut app, driver) = start(markdown);
    wait_for_witness(&mut app, "Visible witness");
    let cells = read_cells(app.screen());
    let (id, texts) = &cells[0];
    let baseline = baseline_of(&cells);
    let (run, range, event) = selection(texts, "Visible witness", 0, 0..15);
    send_selection_to(&mut app, *id, &event);
    app.press(CITE).unwrap();
    let saved = driver.lock().unwrap().captured.take().unwrap();
    assert_eq!(saved.text, event.text);
    assert_eq!(
        frames_until_painted(&mut app, &baseline),
        Some(vec![(0, run, range.collect())])
    );
    assert_eq!(changed_quote_count(&app), 0);
}

#[test]
fn citation_thread_link_ignores_a_whitespace_only_label() {
    let mut document = parse_chat_markdown(
        "See [ ](t3-thread://v1/other-thread) now.",
        false,
        true,
        &Default::default(),
    );
    MarkdownLinkPlugin {
        context: Default::default(),
    }
    .decorate_document(&mut document);
    assert_eq!(document.plain_text(), "See  now.");
}

#[component]
fn CitationFeedbackFixture() -> impl IntoElement {
    let key = ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("thread".into()),
    };
    let citations = ThreadCitations::new(key);
    let feedback = citations.feedback();
    crate::ui::toast::toast_provider(
        nsh_base::button()
            .test_id("report-changed-quote")
            .child(text(t("Report changed quote")))
            .on_press(move || {
                let request = Rc::new(saved_quote("Before quote", "quote"));
                let stale = Rc::new((*request).clone());
                citations.request.set(Some(request.clone()));
                feedback.changed(&stale);
                feedback.changed(&request);
                feedback.changed(&request);
            }),
        crate::ui::toast::Position::BottomRight,
    )
}

#[test]
fn citation_feedback_warns_once_for_each_current_request() {
    let _mount = MOUNT.lock().unwrap();
    let mut app =
        Headless::start(EngineConfig::new(Root::of::<CitationFeedbackFixture>())).unwrap();
    app.first_render().unwrap();
    for count in 1..=2 {
        app.press("id:report-changed-quote").unwrap();
        assert!(app.settle());
        assert_eq!(changed_quote_count(&app), count);
    }
}

#[component]
fn CitationCellTextGuard() -> impl IntoElement {
    use nsh_base::text_view::{Document, Parser, TextViewSource};

    let message = MessageId("message".into());
    let block = crate::screens::thread::blocks::flatten::BlockId {
        message_id: "row".into(),
        index: 0,
    };
    let key = ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("thread".into()),
    };
    let doc: Document = Parser::new().markdown("Before word");
    let source = TextViewSource::new(doc.plain_text());
    let mut citation = crate::screens::thread::citations::CitationDocument::default();
    citation.add(block.clone(), "Before idle", true);
    let selected = signal(false);
    view()
        .test_id(SOURCE.trim_start_matches("id:"))
        .selectable(true)
        .on_text_selection_change({
            let source = source.clone();
            move |event: &nsh_core::element::TextSelectionEvent| {
                assert_eq!(source.selection_range(event), Some(7..11));
                assert!(
                    citation
                        .capture(&key, message.clone(), &block, &source, event)
                        .is_none()
                );
                selected.set(true);
            }
        })
        .child(
            nsh_base::text_view()
                .document(doc)
                .selectable(true)
                .source(Some(source)),
        )
        .child(when(
            move || selected.get(),
            || text(SharedString::from("Checked the mismatch")),
        ))
}

#[test]
fn citation_requires_the_mounted_cell_text_to_equal_the_message_slice() {
    let _mount = MOUNT.lock().unwrap();
    let mut app = Headless::start(EngineConfig::new(Root::of::<CitationCellTextGuard>())).unwrap();
    app.first_render().unwrap();
    let mounted = MountedCitationTexts::read(app.screen(), SOURCE);
    let (_, _, event) = selection(&mounted, "word", 0, 0..4);
    send_selection(&mut app, &event);
    app.wait_for("Checked the mismatch").unwrap();
}

#[component]
fn CitationRetainedTextGuard() -> impl IntoElement {
    use crate::screens::thread::{
        blocks::flatten::BlockId,
        citations::CitationMark,
        markdown::base::{MarkdownCitation, chat_markdown},
    };

    let mark = signal(None);
    let state = ThreadCitations::new(ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("thread".into()),
    });
    provide_context(MarkdownCitation {
        feedback: state.feedback(),
        source: signal(None),
        mark: computed(move || mark.get()),
    });
    crate::ui::toast::toast_provider(
        view()
            .child(
                nsh_base::button()
                    .test_id("mark-stale-citation")
                    .child(text(t("Attempt saved jump")))
                    .on_press(move || {
                        let request = Rc::new(saved_quote("Before word", "word"));
                        state.request.set(Some(request.clone()));
                        mark.set(Some(Rc::new(CitationMark {
                            block: BlockId {
                                message_id: "row".into(),
                                index: 0,
                            },
                            request,
                            rendered: "Before word".into(),
                            range: 7..11,
                        })));
                    }),
            )
            .child(chat_markdown(|| String::from("Before idle"), || false)),
        crate::ui::toast::Position::BottomRight,
    )
}

#[test]
fn citation_drops_a_retained_mark_when_the_cell_text_changes() {
    let _mount = MOUNT.lock().unwrap();
    let mut app =
        Headless::start(EngineConfig::new(Root::of::<CitationRetainedTextGuard>())).unwrap();
    app.first_render().unwrap();
    app.press("id:mark-stale-citation").unwrap();
    assert!(app.settle());
    app.wait_for(CHANGED_QUOTE).unwrap();
    assert_eq!(changed_quote_count(&app), 1);
    assert!(
        app.screen()
            .span_style("text:idle")
            .unwrap()
            .background
            .is_none()
    );
}

#[test]
fn citation_projects_the_entire_decorated_external_link() {
    let (mut app, driver) = start("Visit [OpenAI](https://example.test) today.".into());
    wait_for_witness(&mut app, "penAI");
    let cells = read_cells(app.screen());
    let (id, texts) = &cells[0];
    let baseline = baseline_of(&cells);
    let body = (0..texts.len())
        .find(|&i| texts.content(i).ends_with("penAI"))
        .unwrap();
    let body_end = utf16_len(texts.content(body)) as u32;
    let body_start = body_end - 5;
    let leading = (0..texts.len())
        .find(|&i| texts.content(i).ends_with('O'))
        .unwrap();
    let end = utf16_len(texts.content(leading)) as u32;
    let mut model = SelectionModel::default();
    assert!(model.select_range(
        texts,
        TextPosition::new(body, body_start),
        TextPosition::new(leading, end)
    ));
    let event = mounted_event(&model, texts);
    send_selection_to(&mut app, *id, &event);
    app.press(CITE).unwrap();
    let citation = driver.lock().unwrap().captured.take().unwrap();
    assert_eq!(
        (citation.text.as_str(), citation.start, citation.end),
        ("OpenAI", 6, 12)
    );
    assert_eq!(
        frames_until_painted(&mut app, &baseline),
        Some(vec![
            (0, body, (body_start..body_end).collect()),
            (0, leading, vec![end - 1]),
        ])
    );
}
