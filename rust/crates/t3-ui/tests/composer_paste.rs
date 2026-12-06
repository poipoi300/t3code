//! Composer paste through NSH's synchronous paste hook: the production thread composer over a
//! paired fake environment, driven by real `PasteEvent`s in the headless engine.
//!
//! The clipboard side is what the palette's "Copy thread" writes (`palette_service`'s
//! `thread_chip_fragment` and `clipboard_html`), so a round trip is the real producer's output.

#![cfg(not(target_arch = "wasm32"))]

use std::rc::Rc;
use std::sync::{Arc, Mutex};

use futures::{FutureExt, StreamExt, channel::oneshot};
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::{Value, json};
use t3_client::ClientStore;
use t3_client::composition::{ClientRuntime, Spawner};
use t3_client::navigation::palette_service::{clipboard_html, thread_chip_fragment};
use t3_client::persistence::encode_uri_component;
use t3_client::testing::environment::{self, FakeEnvironment};
use t3_client::types::{EnvironmentId, ThreadId, ThreadKey};
use t3_client::view_logic::context_references::kind_scoped_id;
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;
use t3_ui::keys::bindings::{Keybindings, keyboard_events};
use t3_ui::runtime::{Rt, backend::Unavailable, host::Choice};
use t3_ui::screens::thread::composer::thread_composer;
use t3_ui::state::nav::{Navigator, Route};

const DESKTOP: (f32, f32) = (1280.0, 800.0);
const LINK_B: &str = "https://app.t3.codes/threads/env/thread-b";
const CHIP_B: &str = "[Parser rewrite](t3-context://v1/thread/thread_thread-b)";

fn key() -> ThreadKey {
    ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("thread-a".into()),
    }
}

fn thread_b() -> ThreadKey {
    ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("thread-b".into()),
    }
}

fn projection(question: bool, literal: bool) -> Value {
    if !question {
        return environment::projection("thread-a", "Composer thread", json!([]), json!([]));
    }
    let at = environment::NOW;
    let mut projection = environment::projection(
        "thread-a",
        "Composer thread",
        json!([{"id":"request","nodeId":"node","providerTurnId":null,"nativeRequestRef":null,
            "kind":"user_input","status":"pending",
            "responseCapability":{"type":"live","providerSessionId":"session"},
            "createdAt":at,"resolvedAt":null}]),
        json!([{"type":"user_input_request","id":"input-item","threadId":"thread-a","runId":null,
            "nodeId":"node","providerThreadId":null,"providerTurnId":null,"nativeItemRef":null,
            "parentItemId":null,"ordinal":0,"status":"running","title":null,"startedAt":null,
            "completedAt":null,"updatedAt":at,"requestId":"request",
            "questions":[{"id":"scope","header":"Scope","question":"Which scope should change?",
                "options":[{"label":"Parser only","description":"Touch the parser","value":"parser"}]}]}]),
    );
    if literal {
        let item = projection["turnItems"]
            .as_array_mut()
            .and_then(|items| items.last_mut())
            .expect("the question's item");
        item["questions"][0]["initialAnswer"] = json!("Seed");
    }
    projection
}

#[derive(Clone, PartialEq, Props)]
struct FixtureProps {
    /// Whether the environment accepts file attachments (a staging limit exists).
    files: bool,
    /// Whether an agent's question owns the composer.
    question: bool,
    /// The largest file the environment stages, when it accepts files.
    upload_limit: u64,
    /// Whether the environment lets an answer carry files.
    answer_files: bool,
    /// Whether the question starts from an answer to edit as written.
    literal: bool,
}

/// The production composer, with the client's draft prompt and context-record ids on screen.
#[component]
fn PasteFixture(props: FixtureProps) -> impl IntoElement {
    t3_ui::theme::install(&Default::default());
    let store = ClientStore::default();
    provide_context(Rt::new(
        store.clone(),
        Rc::new(Unavailable("fixture".into())),
        Choice::Demo,
    ));
    provide_context(Navigator::new(Route::Home));
    let keys = Keybindings::attach(store.clone(), signal(vec![]), signal(None));
    provide_context(keys);
    let owner = Owner::current();
    let spawner: Spawner = Rc::new(move |future| {
        owner.run(|| {
            spawn(future);
        });
    });
    let server = FakeEnvironment::new("env", spawner.clone());
    server.set_shell(environment::shell(&[
        ("thread-a", "Composer thread"),
        ("thread-b", "Parser rewrite"),
    ]));
    server.set_thread("thread-a", projection(props.question, props.literal));
    server.edit_config(|config| {
        config["environment"]["capabilities"]["questionAttachments"] = json!(props.answer_files);
        if props.files {
            config["environment"]["capabilities"]["fileAttachments"] =
                json!({"maxUploadBytes":props.upload_limit});
        } else {
            config["environment"]["capabilities"]
                .as_object_mut()
                .expect("environment capabilities")
                .remove("fileAttachments");
        }
    });
    let client = ClientRuntime::new(
        server.platform(),
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let pairing = client.pair(server.pairing());
    let opening = client.clone();
    spawner(
        async move {
            if pairing.await.is_ok() {
                opening.open_thread(&key());
            }
        }
        .boxed_local(),
    );
    let ready = signal(false);
    {
        let client = client.clone();
        let mut changes = store.subscribe();
        spawn(async move {
            while changes.next().await.is_some() {
                let session = client
                    .client(&key().environment)
                    .and_then(|connected| connected.session())
                    .is_some();
                let thread = client
                    .store()
                    .snapshot()
                    .environments
                    .get(&key().environment)
                    .and_then(|environment| environment.threads.get(&key().thread))
                    .is_some_and(|thread| thread.projection.is_some());
                ready.set(session && thread);
            }
        });
    }
    let draft = signal(String::new());
    let records = signal(String::from("[]"));
    let attached = signal(String::from("[]"));
    {
        let drafts = client.composer_drafts();
        let mut changes = drafts.changes();
        spawn(async move {
            while changes.next().await.is_some() {
                draft.set(drafts.view(&key()).prompt.to_string());
                // The draft the editor writes: the thread's, or the active question's.
                let id = drafts.editor_draft_key(&key());
                let document = drafts.document();
                let document = document.borrow();
                let ids = t3_client::thread_views::composer::context_records::draft_chip_records(
                    &document["draftsByThreadKey"][&id],
                )
                .map(|records| records.into_keys().collect::<Vec<_>>())
                .unwrap_or_default();
                records.set(format!("{ids:?}"));
                let files: Vec<String> =
                    document["draftsByThreadKey"]
                        .as_object()
                        .into_iter()
                        .flatten()
                        .flat_map(|(key, draft)| {
                            let owner = if key == &id { "editor" } else { "other" };
                            draft["files"].as_array().into_iter().flatten().filter_map(
                                move |file| Some(format!("{owner}:{}", file["name"].as_str()?)),
                            )
                        })
                        .collect();
                attached.set(format!("{files:?}"));
            }
        });
    }
    let dispatched = signal(String::new());
    // The options the open question's answer has chosen.
    let selected = signal(String::new());
    {
        let session = client.pending_user_input(&key());
        let mut changes = session.changes();
        spawn(async move {
            while changes.next().await.is_some() {
                if let Some(view) = session.view() {
                    selected.set(format!("{:?}", view.selected_option_values));
                }
            }
        });
    }
    let configure = client.clone();
    let transition = client.store().clone();
    let content = view()
        .w_full()
        .h_full()
        .child(
            nsh_base::button()
                .test_id("read-server")
                .on_press(move || {
                    let calls = server.calls("orchestration.dispatchCommand");
                    dispatched.set(calls.last().map(Value::to_string).unwrap_or_default());
                })
                .child(text("Read server")),
        )
        .child(text(move || format!("Last dispatch {}", dispatched.get())))
        .child(text(move || format!("Selected {}", selected.get())))
        .child(
            nsh_base::button()
                .test_id("refuse-answer-files")
                .on_press(move || {
                    let environment = key().environment;
                    let snapshot = configure.store().snapshot();
                    let Some(entry) = snapshot.environments.get(&environment) else {
                        return;
                    };
                    if let Some(config) = entry.config.as_deref() {
                        let mut config = config.clone();
                        config.environment.capabilities.question_attachments = Some(false);
                        configure
                            .store()
                            .set_config(&environment, entry.session, config);
                    }
                })
                .child(text("Refuse answer files")),
        )
        .child(
            nsh_base::button()
                .test_id("toggle-questions")
                .on_press(move || {
                    let snapshot = transition.snapshot();
                    let generation = snapshot.environments[&key().environment].session;
                    transition.update_thread(&key(), generation, |thread| {
                        let current = Rc::make_mut(thread.projection.as_mut().expect("thread"));
                        if current.runtime_requests.is_empty() {
                            let mut asking = projection(true, false);
                            asking["turnItems"][0]["questions"]
                                .as_array_mut()
                                .expect("questions")
                                .push(json!({"id":"next","header":"Next scope",
                                    "question":"Which follow-up should change?","options":[]}));
                            current.runtime_requests =
                                serde_json::from_value(asking["runtimeRequests"].take())
                                    .expect("request");
                            current.turn_items =
                                serde_json::from_value(asking["turnItems"].take()).expect("items");
                        } else {
                            current.runtime_requests.clear();
                            current.turn_items.clear();
                        }
                        true
                    });
                })
                .child(text("Toggle questions")),
        )
        .child(text(move || {
            if ready.get() {
                "Session ready"
            } else {
                "No session"
            }
        }))
        .child(text(move || format!("Client files {}", attached.get())))
        .child(text(move || format!("Client draft {:?}", draft.get())))
        .child(text(move || format!("Client records {}", records.get())))
        .child(thread_composer(client, key()));
    t3_ui::ui::toast::toast_provider(
        keyboard_events(keys, content),
        t3_ui::ui::toast::Position::TopRight,
    )
}

fn start(files: bool) -> Headless {
    start_with(files, false)
}

fn start_with(files: bool, question: bool) -> Headless {
    start_staging(files, question, 1024)
}

fn start_staging(files: bool, question: bool, upload_limit: u64) -> Headless {
    start_fixture(FixtureProps {
        files,
        question,
        upload_limit,
        answer_files: true,
        literal: false,
    })
}

/// A question that owns the composer, on an environment that stages large files.
fn start_question(answer_files: bool, literal: bool) -> Headless {
    let mut app = start_fixture(FixtureProps {
        files: true,
        question: true,
        upload_limit: 1 << 20,
        answer_files,
        literal,
    });
    app.wait_for("text:Which scope should change?")
        .expect("the question owns the composer");
    app
}

fn start_fixture(props: FixtureProps) -> Headless {
    start_picking(props, HeldPicker::default())
}

/// A file picker that answers with `notes.txt`, once `held` is released.
#[derive(Default)]
struct HeldPicker {
    held: Mutex<Option<oneshot::Receiver<()>>>,
}

impl nsh_core::picker::PickerBackend for HeldPicker {
    fn pick_images(&self, _: nsh_core::picker::PickRequest) -> nsh_core::picker::PickFuture {
        unreachable!("Attach files uses the file picker");
    }
    fn pick_files(&self, _: nsh_core::picker::FilePickRequest) -> nsh_core::picker::FilePickFuture {
        let held = self.held.lock().ok().and_then(|mut held| held.take());
        Box::pin(async move {
            if let Some(held) = held {
                let _ = held.await;
            }
            Ok(nsh_core::picker::FilePickSelection::new(vec![
                nsh_core::picker::PickedFile::new(
                    "notes.txt",
                    "text/plain",
                    nsh_core::ImageData::new(b"hello".to_vec()),
                ),
            ]))
        })
    }
}

fn start_picking(props: FixtureProps, picker: HeldPicker) -> Headless {
    let mut config = EngineConfig {
        ui_sets: t3_ui::registries(),
        picker: Some(Arc::new(picker)),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        ..EngineConfig::new(Root::new::<PasteFixture>(move || props.clone()))
    };
    config.environment.os = nsh_core::platform::Os::Linux;
    config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    let mut app = Headless::start(config).expect("composer fixture starts");
    app.wait_for("id:composer-editor")
        .expect("the composer mounts");
    app.wait_for("Session ready")
        .expect("paired and the thread is open");
    app
}

fn paste(app: &mut Headless, text: &str, html: &str) {
    let mut event = nsh_core::PasteEvent::default();
    event.text = text.into();
    event.html = html.into();
    app.paste("id:composer-editor", &event).expect("paste");
    app.settle();
}

fn paste_event(app: &mut Headless, event: &nsh_core::PasteEvent) {
    app.paste("id:composer-editor", event).expect("paste");
    app.settle();
}

fn shows_draft(app: &mut Headless, prompt: &str) -> bool {
    app.screen().shows(&format!("Client draft {prompt:?}"))
}

fn thread_record(environment: &str, thread: &str, label: &str) -> Value {
    json!({
        "version": 1,
        "kind": "thread",
        "contextId": kind_scoped_id("thread", thread),
        "label": label,
        "environmentId": environment,
        "threadId": thread,
        "title": label,
    })
}

fn fragment(records: Vec<Value>) -> Value {
    json!({"version": 1, "source": {"environmentId": "env"}, "records": records})
}

/// The HTML flavour the palette writes for `fragment` beside `text`.
fn html_of(text: &str, fragment: &Value) -> String {
    clipboard_html(text, &fragment.to_string())
}

/// A wrapper that carries `fragment` as an attribute, as another producer might write it.
fn wrapped(attribute: &str, body: &str) -> String {
    format!("<div {attribute}>{body}</div>")
}

fn assert_plain(app: &mut Headless, label: &str, prompt: &str) {
    assert!(
        shows_draft(app, prompt),
        "{label}: the text pasted as text, got {:?}",
        app.screen().texts()
    );
    assert!(
        app.screen().shows("Client records []"),
        "{label}: nothing was imported, got {:?}",
        app.screen().texts()
    );
}

#[test]
fn the_palettes_copy_pastes_back_as_a_thread_chip_backed_by_a_draft_record() {
    let mut app = start(true);
    let fragment = thread_chip_fragment(&thread_b(), "Parser rewrite");
    paste(&mut app, LINK_B, &clipboard_html(LINK_B, &fragment));
    assert!(
        shows_draft(&mut app, CHIP_B),
        "the link became the chip's reference, got {:?}",
        app.screen().texts()
    );
    assert!(
        app.screen().shows("Client records [\"thread_thread-b\"]"),
        "the record is in the draft, got {:?}",
        app.screen().texts()
    );
}

#[test]
fn clearing_a_chip_for_undo_restores_the_empty_composer_placeholder() {
    let mut app = start(true);
    let fragment = thread_chip_fragment(&thread_b(), "Parser rewrite");
    paste(&mut app, LINK_B, &clipboard_html(LINK_B, &fragment));
    app.press_key("ctrl+a").expect("select all");
    app.press_key("backspace").expect("clear the editor");
    app.wait_for("Client draft \"\"").expect("empty draft");
    assert!(app.screen().shows("Client records [\"thread_thread-b\"]"));
    app.wait_for("\u{200b}Ask anything. @ files, $ skills, / commands")
        .expect("the empty editor's placeholder returns");
}

#[test]
fn a_fragment_refused_for_any_reason_pastes_the_text_alone() {
    let mut app = start(true);
    let good = thread_record("env", "thread-b", "Parser rewrite");
    let valid = fragment(vec![good.clone()]);
    let encoded = encode_uri_component(&valid.to_string());
    let mut expected = String::new();
    let mut check = |app: &mut Headless, label: &str, html: String| {
        paste(app, LINK_B, &html);
        expected.push_str(LINK_B);
        assert_plain(app, label, &expected);
    };

    // Past the fragment limit once decoded, though the HTML itself fits.
    let mut padded = valid.clone();
    padded["pad"] = json!("x".repeat(16_000_001));
    check(
        &mut app,
        "oversized after decoding",
        html_of(LINK_B, &padded),
    );

    // More records than a message may carry.
    let many = fragment(
        std::iter::once(good.clone())
            .chain((0..200).map(|index| thread_record("env", &format!("extra-{index}"), "Extra")))
            .collect(),
    );
    check(&mut app, "too many records", html_of(LINK_B, &many));

    // Malformed escapes, a short escape, bytes that are not UTF-8, and JSON that stops short.
    check(
        &mut app,
        "bad percent digits",
        wrapped(
            &format!("data-t3-context-fragment=\"%ZZ{encoded}\""),
            LINK_B,
        ),
    );
    check(
        &mut app,
        "truncated percent escape",
        wrapped(&format!("data-t3-context-fragment=\"{encoded}%4\""), LINK_B),
    );
    check(
        &mut app,
        "invalid UTF-8",
        wrapped(
            &format!("data-t3-context-fragment=\"%FF{encoded}\""),
            LINK_B,
        ),
    );
    check(
        &mut app,
        "malformed JSON",
        wrapped(
            &format!(
                "data-t3-context-fragment=\"{}\"",
                encode_uri_component(&valid.to_string()[..40])
            ),
            LINK_B,
        ),
    );

    // The attribute's text in ordinary HTML is not an attribute.
    for (label, html) in [
        (
            "text node",
            format!("<p>data-t3-context-fragment=\"{encoded}\"</p>"),
        ),
        (
            "comment",
            format!("<!-- <div data-t3-context-fragment=\"{encoded}\"> --><p>{LINK_B}</p>"),
        ),
        (
            "script",
            format!("<script>var a = '<div data-t3-context-fragment=\"{encoded}\">';</script>"),
        ),
        (
            "other attribute's value",
            format!("<a title='data-t3-context-fragment=\"{encoded}\"'>{LINK_B}</a>"),
        ),
        (
            "escaped markup",
            format!("&lt;div data-t3-context-fragment=\"{encoded}\"&gt;"),
        ),
    ] {
        check(&mut app, label, html);
    }

    // The same thread from a machine this agent is not linked to.
    let foreign_link = "https://app.t3.codes/threads/elsewhere/thread-b";
    let foreign = fragment(vec![thread_record(
        "elsewhere",
        "thread-b",
        "Parser rewrite",
    )]);
    paste(&mut app, foreign_link, &html_of(foreign_link, &foreign));
    expected.push_str(foreign_link);
    assert_plain(&mut app, "foreign environment", &expected);
}

#[test]
fn only_records_the_pasted_text_references_are_imported() {
    let mut app = start(true);
    let valid = fragment(vec![
        thread_record("env", "thread-b", "Parser rewrite"),
        thread_record("env", "thread-c", "Never referenced"),
    ]);
    paste(&mut app, LINK_B, &html_of(LINK_B, &valid));
    assert!(shows_draft(&mut app, CHIP_B), "{:?}", app.screen().texts());
    assert!(
        app.screen().shows("Client records [\"thread_thread-b\"]"),
        "the unreferenced record stayed out, got {:?}",
        app.screen().texts()
    );
}

#[test]
fn a_paste_never_sees_the_html_of_the_one_before() {
    let mut app = start(true);
    let valid = fragment(vec![thread_record("env", "thread-b", "Parser rewrite")]);
    // An HTML-only paste inserts nothing and imports nothing.
    paste(&mut app, "", &html_of(LINK_B, &valid));
    assert!(app.screen().shows("Client records []"));
    // The text-only paste right after it has no fragment to use.
    paste(&mut app, LINK_B, "");
    assert_plain(&mut app, "text after an HTML-only paste", LINK_B);
}

#[test]
fn text_left_out_past_the_limit_takes_the_webs_toast_and_inserts_nothing() {
    let mut event = nsh_core::PasteEvent::default();
    event.dropped.text = true;

    let mut app = start(true);
    paste_event(&mut app, &event);
    assert!(
        app.screen().shows("Pasted text is too large to attach"),
        "{:?}",
        app.screen().texts()
    );
    assert!(shows_draft(&mut app, ""));

    // With nowhere to stage a file, the message cannot take it either.
    let mut app = start(false);
    paste_event(&mut app, &event);
    assert!(
        app.screen()
            .shows("Pasted text is too large for this message"),
        "{:?}",
        app.screen().texts()
    );
    assert!(shows_draft(&mut app, ""));
}

#[test]
fn html_left_out_past_the_limit_pastes_the_text_without_chips() {
    let mut app = start(true);
    let mut event = nsh_core::PasteEvent::default();
    event.text = LINK_B.into();
    event.dropped.html = true;
    paste_event(&mut app, &event);
    assert_plain(&mut app, "html left out", LINK_B);
}

#[test]
fn files_all_left_out_reach_the_file_handler_and_take_its_toast() {
    let mut app = start(true);
    let mut event = nsh_core::PasteEvent::default();
    event.dropped.files = 2;
    paste_event(&mut app, &event);
    // Too large and too many look the same here, so the toast claims neither.
    assert!(
        app.screen().shows("Some pasted files were left out"),
        "{:?}",
        app.screen().texts()
    );
    assert!(shows_draft(&mut app, ""));
}

#[test]
fn a_pasted_machine_joins_a_message_but_not_an_answer_to_a_question() {
    let machine = json!({"version":1,"kind":"environment","contextId":"environment_box",
        "label":"Box","environmentId":"box"});
    let text = "[Box](t3-context://v1/environment/environment_box) ";
    let html = html_of(text, &fragment(vec![machine]));

    let mut app = start(true);
    paste(&mut app, text, &html);
    assert!(
        app.screen().shows("Client records [\"environment_box\"]"),
        "{:?}",
        app.screen().texts()
    );

    let mut app = start_with(true, true);
    app.wait_for("text:Which scope should change?")
        .expect("the question owns the composer");
    paste(&mut app, text, &html);
    assert!(
        app.screen().shows("Client records []"),
        "{:?}",
        app.screen().texts()
    );
    assert!(
        shows_draft(&mut app, text),
        "the answer keeps the text as pasted, got {:?}",
        app.screen().texts()
    );
}

#[test]
fn a_thread_url_smuggles_no_record_in_under_a_decoys_id() {
    let mut app = start(true);
    let link = "https://app.t3.codes/threads/unknown-env/any-thread";
    // A thread record answers the link, and a later record takes its context id.
    let mut decoy = thread_record("unknown-env", "any-thread", "Decoy");
    decoy["contextId"] = json!("k0");
    let hidden = json!({"version":1,"kind":"terminal","contextId":"k0","label":"T",
        "terminalId":"t","terminalLabel":"T","lineStart":1,"lineEnd":1,"text":"hidden"});
    paste(
        &mut app,
        link,
        &html_of(link, &fragment(vec![decoy, hidden])),
    );
    assert_plain(&mut app, "decoy swap", link);
}

/// Presses Enter and waits until the server has the message that says `words`.
fn send(app: &mut Headless, words: &str) -> String {
    app.press_key("enter").expect("send with Enter");
    for _ in 0..50 {
        app.settle();
        app.press("id:read-server")
            .expect("read what the server received");
        if let Some(dispatch) = app
            .screen()
            .texts()
            .iter()
            .find(|text| text.starts_with("Last dispatch ") && text.contains(words))
        {
            return dispatch.to_string();
        }
    }
    panic!("no dispatch says {words}: {:?}", app.screen().texts());
}

#[test]
fn a_pasted_chip_deleted_before_sending_takes_its_record_out_of_the_message() {
    let valid = fragment(vec![thread_record("env", "thread-b", "Parser rewrite")]);
    let record = "\"threadId\":\"thread-b\"";

    let mut app = start(true);
    paste(&mut app, LINK_B, &html_of(LINK_B, &valid));
    let kept = send(&mut app, "thread_thread-b");
    assert!(kept.contains(record), "the chip's record is sent: {kept}");

    let mut app = start(true);
    paste(&mut app, LINK_B, &html_of(LINK_B, &valid));
    app.press_key("ctrl+a").expect("select all");
    app.type_text("id:composer-editor", "just words")
        .expect("type over the chip");
    app.wait_for("Client draft \"just words\"").expect("saved");
    let gone = send(&mut app, "just words");
    assert!(!gone.contains(record), "no chip, no record: {gone}");
}

/// `PASTED_TEXT_ATTACHMENT_THRESHOLD_BYTES`: the web never puts this much into the editor.
#[test]
fn a_paste_too_large_to_edit_becomes_a_text_file() {
    let large = "a".repeat(32 * 1024);
    let small = "b".repeat(1024);

    let mut app = start_staging(true, false, 1_000_000);
    paste(&mut app, &large, "");
    app.wait_for("pasted-text.txt")
        .expect("the paste is a file");
    let draft = |app: &mut Headless| {
        let texts = app.screen().texts();
        let draft = texts.iter().find(|text| text.starts_with("Client draft "));
        draft.map(|text| text.to_string()).unwrap_or_default()
    };
    let folded = draft(&mut app);
    assert!(
        folded.starts_with("Client draft \"[pasted-text.txt](t3-context://v1/file/")
            && folded.len() < 200,
        "only the file's chip was inserted, got {folded:?}"
    );
    paste(&mut app, &small, "");
    assert!(draft(&mut app).contains(&small), "a small paste is text");

    let mut app = start_staging(true, false, 1_000_000);
    paste_event(&mut app, &nsh_core::PasteEvent::plain_text(&large));
    assert!(shows_draft(&mut app, &large), "the paste stays inline");
}

#[test]
fn a_key_without_a_paste_cannot_change_the_next_paste() {
    let mut app = start_staging(true, false, 1_000_000);
    app.type_text("id:composer-editor", "x").expect("focus");
    app.press_key("ctrl+shift+v").expect("no clipboard paste");
    paste(&mut app, &"a".repeat(40 * 1024), "");
    app.wait_for("pasted-text.txt")
        .expect("the ordinary paste folds");
}

const TOO_LARGE: &str = "Pasted text is too large for this message";
const NO_FILES: &str = "This question cannot accept attachments.";

/// How many times `name` is on screen on its own, as a file's row or chip shows it.
fn shown_times(app: &mut Headless, name: &str) -> usize {
    app.screen()
        .texts()
        .iter()
        .filter(|text| &text[..] == name)
        .count()
}

/// The answer's own text is as it was and its chosen option is still chosen.
fn assert_answer_untouched(app: &mut Headless) {
    assert!(shows_draft(app, ""), "{:?}", app.screen().texts());
    assert!(
        app.screen().shows("Selected [\"parser\"]"),
        "{:?}",
        app.screen().texts()
    );
}

/// An open question with its option chosen.
fn start_chosen() -> Headless {
    let mut app = start_question(true, false);
    app.press("text:Parser only").expect("choose the option");
    app.wait_for("Selected [\"parser\"]").expect("chosen");
    app
}

#[test]
fn a_large_paste_into_an_answer_joins_the_answers_files() {
    let mut app = start_chosen();
    paste(&mut app, &"word ".repeat(8_000), "");
    app.wait_for("text:pasted-text.txt")
        .expect("the strip shows the answer's file");
    assert_answer_untouched(&mut app);
    assert_eq!(shown_times(&mut app, "pasted-text.txt"), 1, "once, beside");
    assert!(
        app.screen()
            .shows("Client files [\"editor:pasted-text.txt\"]"),
        "the question's draft holds the file, {:?}",
        app.screen().texts()
    );
    // The fake server takes no upload, so the answer is not ready: Enter does nothing.
    app.press_key("enter").expect("Enter on an unready answer");
    app.settle();
    assert!(
        !app.screen().shows("cancelled"),
        "{:?}",
        app.screen().texts()
    );
}

#[test]
fn an_answer_that_takes_no_files_keeps_a_large_paste_or_refuses_one_past_the_limit() {
    let mut app = start_question(false, false);
    let large = "word ".repeat(8_000);
    paste(&mut app, &large, "");
    assert!(shows_draft(&mut app, &large), "the paste stays text");
    assert!(app.screen().shows("Client files []"));
    assert!(!app.screen().shows(TOO_LARGE));

    let mut app = start_question(false, false);
    paste(&mut app, &"word ".repeat(25_000), "");
    assert!(app.screen().shows(TOO_LARGE), "{:?}", app.screen().texts());
    assert!(shows_draft(&mut app, ""));
    assert!(app.screen().shows("Client files []"));
}

#[test]
fn an_answer_that_takes_no_files_refuses_a_pasted_one() {
    let mut app = start_question(false, false);
    let mut event = nsh_core::PasteEvent::default();
    event.files = vec![nsh_core::PastedFile::new(
        "notes.pdf",
        "application/pdf",
        b"%PDF".to_vec(),
    )];
    paste_event(&mut app, &event);
    assert!(app.screen().shows(NO_FILES), "{:?}", app.screen().texts());
    assert!(app.screen().shows("Client files []"));
}

#[test]
fn an_answer_edited_as_written_takes_any_paste_inline() {
    let mut app = start_question(true, true);
    let huge = "word ".repeat(25_000);
    paste(&mut app, &huge, "");
    assert!(!app.screen().shows(TOO_LARGE));
    assert!(
        app.screen().shows("Client files []"),
        "{:?}",
        app.screen().texts()
    );
}

#[test]
fn a_large_copy_of_chips_stays_text_in_an_answer() {
    let machine = json!({"version":1,"kind":"environment","contextId":"environment_box",
        "label":"Box","environmentId":"box"});
    let text = format!(
        "{}[Box](t3-context://v1/environment/environment_box)",
        "word ".repeat(8_000)
    );
    let mut app = start_question(true, false);
    paste(&mut app, &text, &html_of(&text, &fragment(vec![machine])));
    assert!(
        app.screen().shows("Client files []"),
        "copied chips are not a file"
    );
    assert!(shows_draft(&mut app, &text));
}

const PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, b'I', b'H', b'D', b'R', 0, 0, 0,
    1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1f, 0x15, 0xc4, 0x89, 0, 0, 0, 10, b'I', b'D', b'A', b'T',
    0x78, 0x9c, 0x63, 0, 1, 0, 0, 5, 0, 1, 0x0d, 0x0a, 0x2d, 0xb4, 0, 0, 0, 0, b'I', b'E', b'N',
    b'D', 0xae, 0x42, 0x60, 0x82,
];

#[test]
fn files_and_images_pasted_or_picked_into_an_answer_stay_beside_it() {
    let mut app = start_chosen();
    let mut event = nsh_core::PasteEvent::default();
    event.files = vec![
        nsh_core::PastedFile::new("spec.pdf", "application/pdf", b"%PDF".to_vec()),
        nsh_core::PastedFile::new("shot.png", "image/png", PNG.to_vec()),
    ];
    paste_event(&mut app, &event);
    app.wait_for("text:spec.pdf").expect("the pasted file");
    app.wait_for("label:Preview shot.png").expect("the image");
    app.press("role:button[Attach files]").expect("picker");
    app.wait_for("text:notes.txt").expect("the picked file");
    app.settle();
    assert_answer_untouched(&mut app);
    assert_eq!(shown_times(&mut app, "spec.pdf"), 1);
    assert_eq!(shown_times(&mut app, "notes.txt"), 1);
    assert!(
        app.screen()
            .shows("Client files [\"editor:spec.pdf\", \"editor:notes.txt\"]"),
        "{:?}",
        app.screen().texts()
    );
}

/// The picker stays open while the question changes under it.
#[test]
fn files_picked_for_an_answer_that_stopped_taking_them_are_refused() {
    let (release, held) = oneshot::channel();
    let mut app = start_picking(
        FixtureProps {
            files: true,
            question: true,
            upload_limit: 1 << 20,
            answer_files: true,
            literal: false,
        },
        HeldPicker {
            held: Mutex::new(Some(held)),
        },
    );
    app.wait_for("text:Which scope should change?")
        .expect("the question owns the composer");
    app.press("role:button[Attach files]").expect("picker");
    app.press("id:refuse-answer-files")
        .expect("the answer stops taking files");
    app.settle();
    release.send(()).expect("the picker answers");
    app.wait_for(NO_FILES).expect("the refusal");
    assert!(
        app.screen().shows("Client files []"),
        "{:?}",
        app.screen().texts()
    );
}

fn delayed_picker(answer_files: bool) -> (Headless, oneshot::Sender<()>) {
    let (release, held) = oneshot::channel();
    let app = start_picking(
        FixtureProps {
            files: true,
            question: false,
            upload_limit: 1 << 20,
            answer_files,
            literal: false,
        },
        HeldPicker {
            held: Mutex::new(Some(held)),
        },
    );
    (app, release)
}

fn open_questions(app: &mut Headless) {
    app.press("id:toggle-questions").expect("open questions");
    app.wait_for("text:Which scope should change?")
        .expect("question opens");
}

#[test]
fn picker_files_follow_the_next_question() {
    let (mut app, release) = delayed_picker(true);
    open_questions(&mut app);
    let mut wide = t3_ui::theme::tokens_for(&Default::default());
    wide.set_number("chat-content-max-width", 1152.0);
    app.engine().control().set_tokens(Some(wide));
    app.wait_for("role:button[Next question]")
        .expect("wide composer shows the full next-question label");
    app.engine().control().set_tokens(None);
    app.wait_for("role:button[Next]")
        .expect("compact composer shows the short next-question label");
    app.press("text:Parser only").expect("choose the option");
    app.press("role:button[Attach files]").expect("picker");
    app.press("role:button[Next]").expect("next question");
    app.wait_for("text:Which follow-up should change?")
        .expect("next answer is active");
    release.send(()).expect("the picker answers");
    app.wait_for("Client files [\"editor:notes.txt\"]")
        .expect("file in the second answer");
    assert!(shows_draft(&mut app, ""));
}

#[test]
fn picker_files_follow_a_question_that_opens_during_the_dialog() {
    let (mut app, release) = delayed_picker(true);
    app.press("role:button[Attach files]").expect("picker");
    open_questions(&mut app);
    release.send(()).expect("the picker answers");
    app.wait_for("Client files [\"editor:notes.txt\"]")
        .expect("file in the answer");
    assert!(shows_draft(&mut app, ""));
}

#[test]
fn picker_files_are_refused_when_the_new_question_accepts_no_files() {
    let (mut app, release) = delayed_picker(false);
    app.press("role:button[Attach files]").expect("picker");
    open_questions(&mut app);
    release.send(()).expect("the picker answers");
    app.wait_for(NO_FILES).expect("the refusal");
    assert!(app.screen().shows("Client files []"));
}

#[test]
fn picker_files_return_to_the_thread_when_the_question_closes() {
    let (mut app, release) = delayed_picker(true);
    open_questions(&mut app);
    app.press("role:button[Attach files]").expect("picker");
    app.press("id:toggle-questions").expect("close questions");
    app.settle();
    assert!(!app.screen().shows("Which scope should change?"));
    release.send(()).expect("the picker answers");
    app.wait_for("Client files [\"editor:notes.txt\"]")
        .expect("file in the thread draft");
    assert!(
        app.screen()
            .texts()
            .iter()
            .any(|text| text.starts_with("Client draft ") && text.contains("t3-context://v1/file/"))
    );
    assert!(!app.screen().shows(NO_FILES));
}

#[test]
fn context_copied_into_an_answer_resolves_only_what_the_answer_sends() {
    let review = json!({"version":1,"kind":"review-comment","contextId":"review-comment_r",
        "label":"a.rs L1","sectionId":"s","sectionTitle":"Changes","filePath":"a.rs",
        "startIndex":0,"endIndex":0,"rangeLabel":"L1","text":"Fix off-by-one","diff":"+x"});
    let terminal = json!({"version":1,"kind":"terminal","contextId":"terminal_t",
        "label":"Shell line 1","terminalId":"t","terminalLabel":"Shell","lineStart":1,
        "lineEnd":1,"text":"ls"});
    let text = "[a.rs L1](t3-context://v1/review-comment/review-comment_r) \
        [Shell line 1](t3-context://v1/terminal/terminal_t) ";
    let mut app = start_question(true, false);
    paste(
        &mut app,
        text,
        &html_of(text, &fragment(vec![review, terminal])),
    );
    app.wait_for("label:Unavailable context, Shell line 1")
        .expect("an answer sends no terminal output");
    assert_eq!(
        app.screen().matches("label:Unavailable context, a.rs L1"),
        Ok(false),
        "the review comment is sent, so its chip resolves"
    );
    let sent = send(&mut app, "answers");
    assert!(!sent.contains("t3-context://v1/review-comment/"), "{sent}");
    assert!(sent.contains("Fix off-by-one"), "{sent}");
}
