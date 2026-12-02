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
fn AllowlistTimeline() -> impl IntoElement {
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
        ..EngineConfig::new(Root::of::<AllowlistTimeline>())
    };
    config.environment.os = nsh_core::platform::Os::Linux;
    config.clock = nsh_core::time::Clock::manual(std::time::SystemTime::UNIX_EPOCH).with_frames();
    let mut app = Headless::start(config).unwrap();
    app.first_render().unwrap();
    (app, driver)
}

fn send_selection(app: &mut Headless, event: &TextSelectionEvent) {
    use nsh_core::PayloadValue;
    app.engine().control().dispatch_event(
        app.screen().id(SOURCE).unwrap(),
        EventKind::SelectionChange,
        EventPayload::Map(vec![
            ("text", PayloadValue::Str(event.text.clone())),
            (
                "start",
                PayloadValue::Number(f64::from(event.start.unwrap())),
            ),
        ]),
    );
    assert!(app.settle(), "selection event did not settle");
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

fn selection(
    texts: &MountedCitationTexts,
    needle: &str,
    occurrence: usize,
    fragment: Range<usize>,
) -> (usize, Range<u32>, TextSelectionEvent) {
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
    let mut event = TextSelectionEvent::default();
    event.start = Some(model.start_offset(texts));
    event.text = model.text(texts);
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
        context: stopgap_link_context(),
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

#[test]
fn citation_generated_timeline_declines_unknown_constructs() {
    let excluded = [
        "---",
        "<hr>",
        "$x + 1$",
        "$$\nx + 1\n$$",
        "<details open><summary>Title</summary>\n\nBody\n</details>",
        "[external](https://example.test)",
        "[descriptive](/workspace/project/src/main.rs)",
        "<t3-thread://v1/abc>",
        "[short](t3-thread://v1/other-thread)",
        "Note[^1]\n\n[^1]: note",
        "![](local.png)",
        "<img src=\"http://127.0.0.1:9/a.png\">",
        ">",
        "> [!NOTE]",
        "-\n- nonempty",
        "| Col |\n| --- |\n| `src/a.rs` |",
        "[phone](tel:5550123)",
        "#",
        "Literal \u{fffc} placeholder.",
        "Header\n\n```txt\nline\n\n```",
    ];
    let (mut app, driver) = start("Loading allowed citation samples.".into());
    app.wait_for("Loading allowed citation samples.").unwrap();
    for (index, construct) in excluded.iter().enumerate() {
        for salt in 0..4 {
            let witness = format!("Declined{index}Example{salt}Ready");
            let source = quote(&format!("{construct}\n\n{witness} echo echo"));
            let case = Case {
                source,
                witness,
                needle: "echo",
                occurrence: salt % 2,
                fragment: 0..4,
            };
            replace(&mut app, &driver, case.source.clone());
            assert!(!audit(&mut app, &driver, &case, true));
        }
    }
}

#[test]
fn citation_declines_literal_attachment_placeholders() {
    let case = Case {
        source: "Witness \u{fffc}aa".into(),
        witness: "Witness".into(),
        needle: "aa",
        occurrence: 0,
        fragment: 1..2,
    };
    let (mut app, driver) = start(case.source.clone());
    assert!(!audit(&mut app, &driver, &case, true));
}

#[test]
fn citation_declines_prose_after_code_with_a_trailing_blank_line() {
    let case = Case {
        source: quote("Header\n\n```txt\nline\n\n```\n\nWitness aa"),
        witness: "Witness".into(),
        needle: "aa",
        occurrence: 0,
        fragment: 0..1,
    };
    let (mut app, driver) = start(case.source.clone());
    assert!(!audit(&mut app, &driver, &case, true));
}

#[test]
fn citation_declines_repeated_text_after_an_empty_heading() {
    let case = Case {
        source: "#\nWitness aaaa".into(),
        witness: "Witness".into(),
        needle: "aaaa",
        occurrence: 0,
        fragment: 0..1,
    };
    let (mut app, driver) = start(case.source.clone());
    assert!(!audit(&mut app, &driver, &case, true));
}

#[test]
fn citation_declines_a_range_inside_a_nested_code_block() {
    let case = Case {
        source: quote("```txt\ncode contents\n```\n\nWitness after the code."),
        witness: "Witness after the code.".into(),
        needle: "code contents",
        occurrence: 0,
        fragment: 0..13,
    };
    let (mut app, driver) = start(case.source.clone());
    assert!(!audit(&mut app, &driver, &case, true));
}

#[test]
fn citation_declines_file_chips_after_a_resolved_thread_title() {
    let source =
        "See [short](t3-thread://v1/other-thread): `a/sixteen_chars.rs` or `b/sixteen_chars.rs`."
            .to_owned();
    let (mut app, _) = start(source);
    app.wait_for("Long Thread Title Here").unwrap();
    let mounted = MountedCitationTexts::read(app.screen(), SOURCE);
    for (occurrence, expected) in [35, 52].into_iter().enumerate() {
        let (_, _, event) = selection(&mounted, "sixteen_chars.rs", occurrence, 0..16);
        assert_eq!(event.start, Some(expected));
        send_selection(&mut app, &event);
        assert!(!app.screen().matches(CITE).unwrap());
    }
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

fn assert_probe_declines(source: &str, needle: &str, start_offset: u32) {
    let (mut app, driver) = start(source.into());
    wait_for_witness(&mut app, "Witness ");
    let mounted = MountedCitationTexts::read(app.screen(), SOURCE);
    let run = match needle {
        "a" => "aaaa",
        "中" => "中中",
        _ => needle,
    };
    let (_, _, event) = selection(&mounted, run, 0, 0..needle.len());
    assert_eq!(event.start, Some(start_offset), "{source:?}");
    send_selection(&mut app, &event);
    assert!(!app.screen().matches(CITE).unwrap(), "{source:?}");

    let mut parsed = parse_chat_markdown(source, false, true, &Default::default());
    MarkdownLinkPlugin {
        context: stopgap_link_context(),
    }
    .decorate_document(&mut parsed);
    let rendered = parsed.plain_text();
    let from = rendered.rfind(needle).expect("last occurrence");
    let selector = create_assistant_text_selector(
        &rendered,
        utf16_len(&rendered[..from]),
        utf16_len(&rendered[..from + needle.len()]),
    )
    .unwrap();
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
    app.press_key("f10").unwrap();
    app.wait_for("The quoted text has changed").unwrap();
    let after = MountedCitationTexts::read(app.screen(), SOURCE);
    assert_eq!(mounted.len(), after.len(), "{source:?}");
    for (old, new) in mounted.0.iter().zip(&after.0) {
        assert_eq!(backgrounds(old), backgrounds(new), "{source:?}");
    }

    use crate::screens::thread::{
        blocks::flatten::BlockId,
        citations::{CitationMark, mark_document},
    };
    let mark = CitationMark {
        block: BlockId {
            message_id: "assistant-message".into(),
            index: 0,
        },
        rendered,
        range: from..from + needle.len(),
    };
    let original = parsed.clone();
    assert!(
        !mark_document(&mut parsed, &mark),
        "retained highlight for {source:?}"
    );
    assert_eq!(parsed, original);
}

#[test]
fn citation_declines_chip_only_blocks_at_each_depth() {
    for &(source, needle, start) in R21_PROBES {
        assert_probe_declines(source, needle, start);
    }
}

#[test]
fn citation_declines_empty_text_blocks_and_wrappers() {
    for &(source, needle, start) in R22_PROBES {
        assert_probe_declines(source, needle, start);
    }
}

const EMPTY_HTML_LIST: &str = "<ul></ul><p>Witness aaaa</p>";

#[test]
fn citation_declines_empty_html_list() {
    assert_probe_declines(EMPTY_HTML_LIST, "a", 8);
}

#[test]
fn citation_generated_timeline_declines_layout_drift() {
    let (mut app, driver) = start("Loading citation samples.".into());
    app.wait_for("Loading citation samples.").unwrap();
    let templates = R21_PROBES
        .iter()
        .chain(R22_PROBES)
        .map(|&(source, _, _)| source)
        .chain([EMPTY_HTML_LIST]);
    for (index, template) in templates.enumerate() {
        for salt in 0..4 {
            let witness = format!("Drift{index}Case{salt}Ready");
            let replacement = format!("{witness} echo echo");
            let source = template
                .replace("Witness aaaa", &replacement)
                .replace("Witness 中中", &replacement)
                .replace("Witness foo foo", &replacement);
            let case = Case {
                source,
                witness,
                needle: "echo",
                occurrence: salt % 2,
                fragment: 0..4,
            };
            replace(&mut app, &driver, case.source.clone());
            assert!(!audit(&mut app, &driver, &case, true));
        }
    }
}
