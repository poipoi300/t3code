use super::*;
use crate::view_logic::shell::keybindings::compile_config;

fn rules(rules: Value) -> Vec<ResolvedKeybindingRule> {
    compile_config(&serde_json::from_value::<Vec<_>>(rules).expect("TS keybinding rules"))
}

fn key(key: &str, code: &str, ctrl: bool, shift: bool) -> HtmlRenderKeyDown {
    HtmlRenderKeyDown {
        key: key.into(),
        code: code.into(),
        meta: false,
        ctrl,
        shift,
        alt: false,
        repeat: false,
    }
}

fn page() -> HtmlRenderReference {
    HtmlRenderReference {
        attachment_id: "a".into(),
        title: "Chart".into(),
        height: 300.0,
        heights: Vec::new(),
    }
}

#[test]
fn dialog_zoom_steps_a_quarter_between_half_and_double_and_labels_the_percentage() {
    assert_eq!(step_html_render_zoom(1.0, 1), 1.25);
    assert_eq!(step_html_render_zoom(1.0, -1), 0.75);
    assert_eq!(
        step_html_render_zoom(2.0, 1),
        2.0,
        "the zoom-in button stops at 200%"
    );
    assert_eq!(
        step_html_render_zoom(0.5, -1),
        0.5,
        "the zoom-out button stops at 50%"
    );
    assert_eq!(html_render_zoom_label(1.0), "100%");
    assert_eq!(html_render_zoom_label(0.75), "75%");
    assert_eq!(html_render_zoom_label(2.0), "200%");
}

#[test]
fn the_zoom_a_page_is_told_is_always_one_ts_could_set() {
    assert_eq!(
        html_render_zoom_message(1.25),
        json!({"jsonrpc":"2.0","method":"t3/notifications/zoom","params":{"zoom":1.25}})
    );
    assert_eq!(html_render_zoom_message(9.0)["params"]["zoom"], 2.0);
    assert_eq!(html_render_zoom_message(0.01)["params"]["zoom"], 0.5);
    assert_eq!(html_render_zoom_message(f64::NAN)["params"]["zoom"], 1.0);
    assert_eq!(
        html_render_zoom_message(f64::INFINITY)["params"]["zoom"],
        1.0
    );
}

#[test]
fn a_zoomed_frame_lays_the_page_out_narrower_and_draws_it_taller() {
    let page = page();
    // No measurement yet: the agent's height, drawn twice as tall.
    assert_eq!(
        zoomed_html_render_frame_height(&page, 728.0, None, 2.0),
        600.0
    );
    assert_eq!(
        zoomed_html_render_frame_height(&page, 728.0, None, 1.0),
        300.0
    );
    // A zoomed page measures itself zoomed: 1,000 pixels at 200% is 500 of its own.
    assert_eq!(
        zoomed_html_render_frame_height(&page, 728.0, Some(1_000.0), 2.0),
        1_000.0
    );
    // The TS bounds apply to the page's own pixels.
    assert_eq!(
        zoomed_html_render_frame_height(&page, 728.0, Some(50.0), 2.0),
        160.0
    );
    assert_eq!(
        zoomed_html_render_frame_height(&page, 728.0, Some(50_000.0), 2.0),
        40_000.0
    );
    assert_eq!(
        zoomed_html_render_frame_height(&page, 728.0, Some(30_000.0), 0.5),
        10_000.0
    );
    // A hostile level never divides by zero or grows without bound.
    assert_eq!(
        zoomed_html_render_frame_height(&page, 728.0, Some(1_000.0), 0.0),
        zoomed_html_render_frame_height(&page, 728.0, Some(1_000.0), 0.5)
    );
}

#[test]
fn image_requests_take_only_web_and_inline_images_with_a_bounded_label() {
    let open = |params: Value| {
        read_html_render_image_request(
            &json!({"jsonrpc":"2.0","method":"t3/notifications/open-image","params":params}),
        )
    };
    let one = |src: &str, name: &str| HtmlRenderImageRequest {
        images: vec![HtmlRenderImage {
            src: src.into(),
            name: name.into(),
        }],
        index: 0,
    };
    assert_eq!(
        open(json!({"src":"https://x.test/a.png","name":"  A chart  "})),
        Some(one("https://x.test/a.png", "A chart"))
    );
    assert_eq!(
        open(json!({"src":"DATA:IMAGE/png;base64,AA==","name":""})),
        Some(one("DATA:IMAGE/png;base64,AA==", "Image"))
    );
    for src in [
        "javascript:alert(1)",
        "data:text/html,<script>",
        "blob:https://x.test/1",
        "file:///etc/passwd",
        "//x.test/a.png",
        "/a.png",
    ] {
        assert_eq!(open(json!({"src":src})), None, "{src}");
    }
    assert_eq!(open(json!({"src":7})), None);
    assert_eq!(open(json!("https://x.test/a.png")), None);
    assert_eq!(
        read_html_render_image_request(
            &json!({"jsonrpc":"2.0","method":"t3/notifications/open-link","params":{"src":"https://x.test/a.png"}})
        ),
        None
    );
    assert_eq!(
        read_html_render_image_request(
            &json!({"jsonrpc":"1.0","method":"t3/notifications/open-image","params":{"src":"https://x.test/a.png"}})
        ),
        None
    );
    // 199 letters then an emoji: the label never ends on half of it.
    let long = format!("{}😀tail", "a".repeat(199));
    let label = &open(json!({"src":"https://x.test/a.png","name":long}))
        .expect("image")
        .images[0]
        .name;
    assert_eq!(label, &"a".repeat(199));
    let exact = "b".repeat(250);
    let label = &open(json!({"src":"https://x.test/a.png","name":exact}))
        .expect("image")
        .images[0]
        .name;
    assert_eq!(label.len(), 200);
}

#[test]
fn an_image_request_keeps_the_page_gallery_only_when_the_clicked_image_is_in_it() {
    let open = |params: Value| {
        read_html_render_image_request(
            &json!({"jsonrpc":"2.0","method":"t3/notifications/open-image","params":params}),
        )
        .expect("image")
    };
    let gallery = json!([
        {"src":"https://x.test/1.png","name":"One"},
        {"src":"javascript:bad","name":"Skipped"},
        {"src":"https://x.test/2.png","name":"Two"},
        "not an image"
    ]);
    let request =
        open(json!({"src":"https://x.test/2.png","name":"Two","images":gallery,"index":2}));
    assert_eq!(request.index, 1);
    assert_eq!(
        request
            .images
            .iter()
            .map(|image| image.name.as_str())
            .collect::<Vec<_>>(),
        ["One", "Two"]
    );
    // The index points at another image: only the clicked one opens.
    let mismatch = open(json!({"src":"https://x.test/2.png","images":gallery,"index":0}));
    assert_eq!(mismatch.images.len(), 1);
    assert_eq!(mismatch.images[0].src, "https://x.test/2.png");
    // An index that is not the clicked position (or not a number) opens only the clicked image.
    for index in [json!("2"), json!(-1), json!(7), json!(null)] {
        let request = open(json!({"src":"https://x.test/2.png","images":gallery,"index":index}));
        assert_eq!(request.images.len(), 1, "{index}");
    }
    // An older bootstrap sends no gallery.
    assert_eq!(open(json!({"src":"https://x.test/2.png"})).images.len(), 1);
}

#[test]
fn key_reports_need_a_key_and_a_code_and_read_only_true_modifiers() {
    let read = |params: Value| {
        read_html_render_key_down(
            &json!({"jsonrpc":"2.0","method":"t3/notifications/keydown","params":params}),
        )
    };
    assert_eq!(
        read(
            json!({"key":"k","code":"KeyK","ctrlKey":true,"metaKey":"yes","shiftKey":1,"repeat":true})
        ),
        Some(HtmlRenderKeyDown {
            key: "k".into(),
            code: "KeyK".into(),
            meta: false,
            ctrl: true,
            shift: false,
            alt: false,
            repeat: true,
        })
    );
    assert_eq!(read(json!({"key":"k"})), None);
    assert_eq!(read(json!({"code":"KeyK"})), None);
    assert_eq!(read(json!({"key":1,"code":"KeyK"})), None);
    assert_eq!(read(json!(null)), None);
    assert_eq!(
        read_html_render_key_down(
            &json!({"jsonrpc":"2.0","method":"t3/notifications/shortcuts","params":{"key":"k","code":"KeyK"}})
        ),
        None
    );
}

#[test]
fn only_commands_that_change_what_the_reader_sees_may_be_replayed() {
    for command in [
        "commandPalette.toggle",
        "filePicker.toggle",
        "projectSearch.toggle",
        "chat.find",
        "sidebar.toggle",
        "rightPanel.toggle",
        "rightPanel.toggleMaximized",
        "threadPanel.toggle",
        "terminal.toggle",
        "preview.toggle",
        "navigation.back",
        "navigation.forward",
        "thread.previous",
        "thread.next",
        "thread.jump.1",
        "thread.jump.9",
        "modelPicker.jump.1",
        "modelPicker.jump.9",
    ] {
        assert!(is_html_render_shortcut_command(command), "{command}");
    }
    for command in [
        "chat.new",
        "chat.newLocal",
        "terminal.new",
        "thread.jump.10",
        "thread.jump.0",
        "composer.submit",
        "",
    ] {
        assert!(!is_html_render_shortcut_command(command), "{command}");
    }
}

#[test]
fn the_page_learns_the_cmd_ctrl_chords_of_allowed_commands_and_every_other_binding() {
    let app = rules(json!([
        {"key":"mod+k","command":"commandPalette.toggle"},
        {"key":"mod+b","command":"sidebar.toggle"},
        {"key":"j","command":"thread.next"},
        {"key":"mod+shift+o","command":"chat.new"}
    ]));
    let environment = rules(json!([{"key":"mod+e","command":"terminal.new"}]));
    let linux = HtmlRenderShortcuts::new(&app, &environment, "Linux x86_64");
    assert_eq!(
        linux.message(),
        json!({"jsonrpc":"2.0","method":"t3/notifications/shortcuts","params":{
            "shortcuts":[
                {"key":"k","metaKey":false,"ctrlKey":true,"shiftKey":false,"altKey":false},
                {"key":"b","metaKey":false,"ctrlKey":true,"shiftKey":false,"altKey":false}
            ],
            "blocked":[
                {"key":"o","metaKey":false,"ctrlKey":true,"shiftKey":true,"altKey":false},
                {"key":"e","metaKey":false,"ctrlKey":true,"shiftKey":false,"altKey":false}
            ]
        }})
    );
    let mac = HtmlRenderShortcuts::new(&app, &[], "MacIntel");
    assert_eq!(
        mac.shortcuts[0],
        HtmlRenderShortcut {
            key: "k".into(),
            meta_key: true,
            ctrl_key: false,
            shift_key: false,
            alt_key: false,
        }
    );
    // An allowed command bound twice to one chord is forwarded once.
    let twice = rules(json!([
        {"key":"mod+k","command":"commandPalette.toggle"},
        {"key":"mod+k","command":"filePicker.toggle"}
    ]));
    assert_eq!(
        HtmlRenderShortcuts::new(&twice, &[], "Linux")
            .shortcuts
            .len(),
        1
    );
}

#[test]
fn a_forged_key_code_pair_or_a_named_key_cannot_reach_another_command() {
    let app = rules(json!([
        {"key":"mod+k","command":"commandPalette.toggle"},
        {"key":"mod+o","command":"chat.new"},
        {"key":"mod+[","command":"navigation.back"}
    ]));
    let policy = HtmlRenderShortcuts::new(&app, &[], "Linux");
    assert!(policy.allows(&key("k", "KeyK", true, false), "Linux"));
    // A Latin letter is read as itself, whatever the code.
    assert!(!policy.allows(&key("o", "KeyK", true, false), "Linux"));
    // Another layout's letter is read by its code too.
    assert!(policy.allows(&key("л", "KeyK", true, false), "Linux"));
    assert!(!policy.allows(&key("л", "KeyO", true, false), "Linux"));
    // A key and a code naming two bindings: either could be meant, so neither runs.
    assert!(!policy.allows(&key("[", "KeyO", true, false), "Linux"));
    // No such chord.
    assert!(!policy.allows(&key("k", "KeyK", false, false), "Linux"));
    assert!(!policy.allows(&key("k", "KeyK", true, true), "Linux"));
    // A named key is taken only as the shortcut's own key.
    assert!(policy.allows(&key("[", "BracketLeft", true, false), "Linux"));
    assert!(!policy.allows(&key("Enter", "BracketLeft", true, false), "Linux"));
    assert!(!policy.allows(&key("ArrowLeft", "BracketLeft", true, false), "Linux"));
    assert!(policy.allows(&key("Dead", "BracketLeft", true, false), "Linux"));
    // The thread's environment's binding of another command blocks the chord too.
    let environment = rules(json!([{"key":"mod+k","command":"terminal.new"}]));
    let blocked = HtmlRenderShortcuts::new(&app, &environment, "Linux");
    assert!(!blocked.allows(&key("k", "KeyK", true, false), "Linux"));
}

#[test]
fn a_page_key_runs_only_an_allowed_command_the_live_bindings_resolve() {
    let app = rules(json!([
        {"key":"mod+k","command":"commandPalette.toggle"},
        {"key":"mod+o","command":"chat.new"}
    ]));
    let policy = HtmlRenderShortcuts::new(&app, &[], "Linux");
    let context = MatchContext::new(true);
    assert_eq!(
        policy
            .command(&key("k", "KeyK", true, false), &app, "Linux", &context)
            .as_deref(),
        Some("commandPalette.toggle")
    );
    assert_eq!(
        policy.command(&key("o", "KeyO", true, false), &app, "Linux", &context),
        None
    );
    // The bindings changed after the page learned its list: Ctrl+K now starts a thread.
    let changed = rules(json!([{"key":"mod+k","command":"chat.new"}]));
    assert_eq!(
        policy.command(&key("k", "KeyK", true, false), &changed, "Linux", &context),
        None
    );
}

#[test]
fn only_base64_inline_images_are_drawn_from_their_bytes() {
    assert_eq!(
        inline_image_bytes("data:image/png;base64,aGk="),
        Some(b"hi".to_vec())
    );
    assert_eq!(
        inline_image_bytes("DATA:IMAGE/PNG;name=a.png;BASE64,aGk="),
        Some(b"hi".to_vec())
    );
    for src in [
        "https://x.test/a.png",
        "data:image/svg+xml,<svg/>",
        "data:text/plain;base64,aGk=",
        "data:image/png;base64,a?k=",
        "data:image/png;base64,aGk",
        "data:image/png;base64",
        "data:;base64,aGk=",
    ] {
        assert_eq!(inline_image_bytes(src), None, "{src}");
    }
}
