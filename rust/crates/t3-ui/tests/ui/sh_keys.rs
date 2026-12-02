//! SH-KEYS: production config subscription and native binding replacement.

use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::json;
use t3_client::ClientStore;
use t3_client::connection::{ConnectionState, Phase as ConnectionPhase};
use t3_client::types::EnvironmentId;
use t3_client::view_logic::shell::keybindings::compile_config;
use t3_contracts::server::ServerConfig;
use t3_ui::keys::bindings::{Keybindings, Phase, Scope, bindings_host, install_shell_commands};
use t3_ui::runtime::backend::EnvironmentEntry;
use t3_ui::state::nav::{Navigator, Route};
use t3_ui::state::panels::Panels;

use crate::support::{DESKTOP, PHONE};

fn config(environment: &EnvironmentId, key: &str, when: &str) -> ServerConfig {
    let mut config: ServerConfig = serde_json::from_str(
        include_str!("../../../../fixtures/samples/ServerConfig.jsonl")
            .lines()
            .next()
            .expect("config sample"),
    )
    .expect("canonical config");
    config.environment.environment_id = environment.clone();
    config.keybindings.0 = compile_config(&[serde_json::from_value(json!({
        "key": key, "command": "sidebar.toggle", "when": when,
    }))
    .expect("custom shortcut")]);
    config
}

#[component]
fn KeybindingsFixture() -> impl IntoElement {
    let store = ClientStore::default();
    let environment = EnvironmentId("a".into());
    let generation = store.begin_session(environment.clone());
    let catalogue = signal(vec![EnvironmentEntry {
        id: environment.clone(),
        label: "a".into(),
        routes: Vec::new(),
        damaged: false,
        state: ConnectionState {
            phase: ConnectionPhase::Connected,
            ..Default::default()
        },
    }]);
    let primary = signal(None);
    let keys = Keybindings::attach(store.clone(), catalogue, primary);
    let panels = Panels::new();
    let nav = Navigator::new(Route::Home);
    install_shell_commands(keys, panels, nav);
    let custom = environment.clone();
    let source = store.clone();
    let reset = environment.clone();
    let source_reset = store.clone();
    let scoped = signal(false);
    let count = signal(0);
    let custom_count = count;
    let editor = element_ref();
    keys.context.focus_within(editor, "editableFocus");
    view()
        .w_full()
        .h_full()
        .child(bindings_host(keys))
        .child(text(move || {
            SharedString::from(if panels.sidebar_open.get() {
                "sidebar open"
            } else {
                "sidebar closed"
            })
        }))
        .child(text(move || format!("newest {}", count.get())))
        .child(
            nsh_base::button()
                .test_id("remap")
                .on_press(move || {
                    assert!(source.set_config(
                        &custom,
                        generation,
                        config(&custom, "mod+y", "!editableFocus")
                    ));
                })
                .child(text(SharedString::from("remap"))),
        )
        .child(
            nsh_base::button()
                .test_id("restore")
                .on_press(move || {
                    assert!(source_reset.set_config(
                        &reset,
                        generation,
                        config(&reset, "mod+b", "true")
                    ));
                })
                .child(text(SharedString::from("restore"))),
        )
        .child(nsh_base::input().element_ref(&editor).test_id("editing"))
        .child(
            nsh_base::button()
                .test_id("primary-loading")
                .on_press(move || primary.set(Some(EnvironmentId("loading".into()))))
                .child(text(SharedString::from("primary"))),
        )
        .child(
            nsh_base::button()
                .test_id("remove-primary")
                .on_press(move || primary.set(None))
                .child(text(SharedString::from("remove primary"))),
        )
        .child(
            nsh_base::button()
                .test_id("standalone")
                .on_press(move || nav.open(Route::Pair))
                .child(text(SharedString::from("standalone"))),
        )
        .child(
            nsh_base::button()
                .test_id("menu")
                .on_press(move || keys.dispatch_menu("sidebar.toggle"))
                .child(text(SharedString::from("menu"))),
        )
        .child(
            nsh_base::button()
                .test_id("new-scope")
                .on_press(move || scoped.update(|value| *value = !*value))
                .child(text(SharedString::from("scope"))),
        )
        .child(when(
            move || scoped.get(),
            move || {
                keys.register(
                    Scope {
                        phase: Phase::Capture,
                        ..Default::default()
                    }
                    .command("sidebar.toggle", move |event| {
                        event.claim();
                        custom_count.update(|count| *count += 1);
                        true
                    }),
                );
                view()
            },
        ))
}

fn start(window: (f32, f32)) -> Headless {
    let mut app = Headless::start(EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(window.0), px(window.1)),
        ..EngineConfig::new(Root::of::<KeybindingsFixture>())
    })
    .expect("keys engine");
    app.first_render().expect("bindings mounted");
    app
}

#[test]
fn config_edits_replace_defaults_and_editable_when_conditions_remove_native_bindings() {
    for window in [DESKTOP, PHONE] {
        let mut app = start(window);
        app.press_key("mod+b").expect("default shortcut");
        app.wait_for("sidebar closed").expect("default runs");
        app.press("id:remap").expect("server config arrives");
        app.press_key("mod+b").expect("old chord");
        assert!(app.screen().shows("sidebar closed"));
        app.press_key("mod+y").expect("new chord");
        app.wait_for("sidebar open")
            .expect("configured command runs");
        app.type_text("id:editing", "text").expect("editable focus");
        app.press_key("mod+y").expect("guarded chord");
        assert!(app.screen().shows("sidebar open"));
        app.press("id:restore")
            .expect("server removes editable guard");
        app.press_key("mod+b").expect("new config");
        app.wait_for("sidebar closed").expect("no stale guard");
    }
}

#[test]
fn primary_loading_stays_authoritative_and_scope_cleanup_restores_the_older_handler() {
    let mut app = start(DESKTOP);
    app.press("id:remap").expect("custom config");
    app.press("id:primary-loading").expect("primary selected");
    app.press_key("mod+y").expect("unrelated custom chord");
    assert!(app.screen().shows("sidebar open"));
    app.press_key("mod+b").expect("primary defaults");
    app.wait_for("sidebar closed")
        .expect("defaults while primary loads");
    app.press("id:remove-primary").expect("primary removed");
    app.press("id:new-scope").expect("mount newest scope");
    app.press_key("mod+y").expect("newest wins");
    app.wait_for("newest 1").expect("newest ran once");
    assert!(app.screen().shows("sidebar closed"));
    app.press("id:new-scope").expect("unmount newest scope");
    app.press_key("mod+y").expect("older handler restored");
    app.wait_for("sidebar open").expect("older scope runs");
    assert!(app.screen().shows("newest 1"));
    app.press("id:menu").expect("desktop menu action");
    app.wait_for("sidebar closed")
        .expect("menu shares the shell action");
    app.press("id:standalone").expect("leave workspace");
    app.press("id:menu").expect("menu on standalone page");
    app.press_key("mod+y").expect("shortcut on standalone page");
    assert!(app.screen().shows("sidebar closed"));
}

#[test]
fn raw_event_adapter_preserves_physical_identity_repeats_and_releases() {
    let mut raw = nsh_core::KeyEvent::default();
    raw.key = "ф".into();
    raw.code = "KeyA".into();
    raw.repeat = true;
    raw.modifiers.cmd = true;
    let event = t3_ui::keys::bindings::client_event(&raw, false, true);
    assert_eq!(event.key, "ф");
    assert_eq!(event.code, "KeyA");
    assert_eq!(event.event_type.as_deref(), Some("keyup"));
    assert!(event.repeat && event.editable_focus && event.modifiers.meta);
    assert!(!event.modifiers.ctrl);

    raw.key = "AltGraph".into();
    raw.code = "AltRight".into();
    assert!(t3_ui::keys::bindings::client_event(&raw, true, false).alt_graph);

    raw.key = "[".into();
    raw.code = "Digit8".into();
    raw.modifiers.cmd = false;
    raw.modifiers.ctrl = true;
    raw.modifiers.alt = true;
    // No layout base or AltGraph state accompanies this transition.
    assert!(!t3_ui::keys::bindings::client_event(&raw, true, false).alt_graph);

    raw.key = "8".into();
    assert!(!t3_ui::keys::bindings::client_event(&raw, true, false).alt_graph);
}

pub(super) static NSH_FIXTURES: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(super) fn register_editable_focus_probe(keys: Keybindings) -> Signal<u32> {
    let count = signal(0);
    let rules = compile_config(&["2", "x", "z"].map(|key| {
        serde_json::from_value(json!({
            "key": key, "command": "sidebar.toggle", "when": "!editableFocus",
        }))
        .expect("focus-sensitive binding")
    }));
    keys.register(
        Scope {
            phase: Phase::Capture,
            keybindings: Some(std::rc::Rc::new(move || rules.clone())),
            ..Default::default()
        }
        .command("sidebar.toggle", move |event| {
            event.claim();
            count.update(|count| *count += 1);
            true
        }),
    );
    count
}

pub(super) fn expect_editable_focus_text(app: &mut Headless, selector: &str) {
    app.clear(selector).expect("clear field");
    app.type_text(selector, "").expect("focus field");
    app.press_keys(&["a", "x", "z"]).expect("type letter keys");
    assert_eq!(app.screen().input_text(selector), Ok(Some("axz")));
}

#[derive(Clone, PartialEq, Props)]
struct EditableFocusProps {
    field: String,
}

#[component]
fn EditableFocusFixture(props: EditableFocusProps) -> impl IntoElement {
    use t3_ui::{
        screens::sidebar::{
            actions::thread_rename_input,
            chrome::{SidebarThreadHeaderProps, sidebar_thread_header},
        },
        theme::{self, ThemeChoice},
        ui::{
            combobox,
            command::{CommandOptions, CommandState, InputOptions, command_input},
            menu::menu_search_input,
            slider::{NumberFieldProps, NumberFieldSize, number_field_control},
        },
    };

    theme::install(&ThemeChoice::default());
    provide_context(Navigator::new(Route::Home));
    let keys = Keybindings::attach(ClientStore::default(), signal(vec![]), signal(None));
    provide_context(keys);
    let count = register_editable_focus_probe(keys);
    let field = match props.field.as_str() {
        "search" => sidebar_thread_header(
            SidebarThreadHeaderProps::new(signal(String::new()), true.into()),
            view,
        )
        .into_element(),
        "rename" => thread_rename_input(signal(String::new()), || {}, || {}).into_element(),
        "command" => command_input(
            CommandState::new(Vec::new, CommandOptions::default(), |_| {}),
            InputOptions::new("Command query", ""),
        )
        .into_element(),
        "combobox" => combobox::combobox_input(
            combobox::ComboboxState::new(Vec::new, combobox::Options::default()),
            combobox::InputOptions::new("Combo query"),
        )
        .into_element(),
        "menu" => menu_search_input(
            signal(String::new()),
            String::new(),
            "Menu query".into(),
            || false,
        )
        .into_element(),
        "number" => {
            let value = signal(None);
            number_field_control(
                NumberFieldProps::new("Number query", Prop::bind(move || value.get())),
                NumberFieldSize::Default,
                move |next| value.set(next),
            )
            .into_element()
        }
        _ => unreachable!(),
    };
    view()
        .w_full()
        .h_full()
        .child(bindings_host(keys))
        .child(text(move || format!("Shortcut presses {}", count.get())))
        .child(field)
}

fn start_editable_focus(field: &'static str) -> Headless {
    let mut sets = t3_ui::registries();
    let mut registry = Registry::new();
    registry.register::<EditableFocusFixture>();
    sets.push(registry);
    let mut app = Headless::start(EngineConfig {
        ui_sets: sets,
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        ..EngineConfig::new(Root::new::<EditableFocusFixture>(move || {
            EditableFocusProps {
                field: field.into(),
            }
        }))
    })
    .expect("focus fixture");
    app.first_render().expect("render the focus fixture");
    app
}

fn assert_editable_focus(field: &'static str, selector: &str) {
    let mut app = start_editable_focus(field);
    app.wait_for(selector).expect("field mounted");
    expect_editable_focus_text(&mut app, selector);
    assert!(app.screen().shows("Shortcut presses 0"));
}

#[test]
fn editable_focus_sidebar_search() {
    assert_editable_focus("search", "id:sidebar-thread-search");
}

#[test]
fn editable_focus_sidebar_rename() {
    assert_editable_focus("rename", "label:Thread title");
}

#[test]
fn editable_focus_command_query() {
    assert_editable_focus("command", "label:Command query");
}

#[test]
fn editable_focus_number_input() {
    let mut app = start_editable_focus("number");
    let selector = "label:Number query";
    app.type_text(selector, "").expect("focus number input");
    app.press_keys(&["1", "2", "3"]).expect("type digits");
    assert_eq!(app.screen().input_text(selector), Ok(Some("123")));
    assert!(app.screen().shows("Shortcut presses 0"));
}

#[test]
fn editable_focus_combobox_query() {
    assert_editable_focus("combobox", "label:Combo query");
}

#[test]
fn editable_focus_menu_query() {
    assert_editable_focus("menu", "label:Menu query");
}

struct RawConstructorImports {
    statement: regex::Regex,
    name: regex::Regex,
}

impl RawConstructorImports {
    fn new() -> Self {
        Self {
            statement: regex::Regex::new(r"\buse\s+(?:nsh_base|nsh_core)\b[^;]*;")
                .expect("NSH import pattern"),
            name: regex::Regex::new(r"\b(input|number_input|time_field|terminal)\b(\s*::)?")
                .expect("raw constructor name pattern"),
        }
    }

    fn find<'a>(&'a self, source: &'a str) -> impl Iterator<Item = (usize, &'a str)> {
        self.statement.find_iter(source).flat_map(|statement| {
            self.name
                .captures_iter(statement.as_str())
                // `input::Something` names a module path.
                .filter(|capture| capture.get(2).is_none())
                .filter_map(move |capture| {
                    capture
                        .get(1)
                        .map(|name| (statement.start(), name.as_str()))
                })
        })
    }
}

#[test]
fn editable_focus_guard_recognizes_terminal_constructor_imports() {
    let imports = RawConstructorImports::new();
    for (source, expected) in [
        (
            "use nsh_base::terminal; fn demo() { terminal(); }",
            vec!["terminal"],
        ),
        (
            "use nsh_base::{terminal as create, input}; fn demo() { create(); }",
            vec!["terminal", "input"],
        ),
        ("use nsh_base::input::Input;", vec![]),
    ] {
        assert_eq!(
            imports
                .find(source)
                .map(|(_, name)| name)
                .collect::<Vec<_>>(),
            expected,
            "{source}"
        );
    }
}

#[test]
fn editable_focus_raw_input_constructors_stay_at_the_focus_boundary() {
    use std::{fs, path::Path};

    let raw = regex::Regex::new(
        r"\b(?:nsh_base|nsh_core(?:::element)?)\s*::\s*(input|number_input|time_field)\s*\(",
    )
    .expect("raw input constructor pattern");
    let terminal = regex::Regex::new(r"\bnsh_base\s*::\s*terminal\s*\(")
        .expect("terminal constructor pattern");
    let bounded_terminal = regex::Regex::new(
        r#"(?xms) ^[\x20\t]* \.element_ref\(&crate::ui::input::editable_input_boundary\(\)\) \s*
          (?: \.app_class\(tw\(\s*"[^"]*"\s*,?\s*\)\) \s*)? (?: \.h\([^\n]*?\) \s*)?
          \.child\( \s* (nsh_base\s*::\s*terminal\s*\()"#,
    )
    .expect("terminal with its editable-focus parent");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut dirs = vec![root.clone()];
    let mut violations = Vec::new();
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).expect("source directory") {
            let entry = entry.expect("source entry");
            let path = entry.path();
            if entry.file_type().expect("source entry type").is_dir() {
                dirs.push(path);
                continue;
            }
            if path.extension().is_none_or(|ext| ext != "rs") {
                continue;
            }
            let file = path.strip_prefix(&root).expect("path below src");
            let source = fs::read_to_string(&path).expect("read Rust source");
            let bounded = bounded_terminal
                .captures_iter(&source)
                .filter_map(|capture| capture.get(1).map(|call| call.start()))
                .collect::<std::collections::BTreeSet<_>>();
            for call in terminal.find_iter(&source) {
                if !bounded.contains(&call.start()) {
                    let line = source[..call.start()].lines().count();
                    violations.push(format!("{}:{line}: terminal", file.display()));
                }
            }
            for capture in raw.captures_iter(&source) {
                let kind = &capture[1];
                if file != Path::new("ui/input.rs") {
                    let start = capture.get(0).expect("whole match").start();
                    let line = source[..start]
                        .bytes()
                        .filter(|byte| *byte == b'\n')
                        .count()
                        + 1;
                    violations.push(format!("{}:{line}: {kind}", file.display()));
                }
            }
        }
    }
    // A bare call to an imported constructor would evade the checks above.
    let imports = RawConstructorImports::new();
    let mut dirs = vec![root.clone()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).expect("source directory") {
            let entry = entry.expect("source entry");
            let path = entry.path();
            if entry.file_type().expect("source entry type").is_dir() {
                dirs.push(path);
                continue;
            }
            if path.extension().is_none_or(|ext| ext != "rs") {
                continue;
            }
            let file = path.strip_prefix(&root).expect("path below src");
            let source = fs::read_to_string(&path).expect("read Rust source");
            for (start, name) in imports.find(&source) {
                if file != Path::new("ui/input.rs") || name == "terminal" {
                    let line = source[..start]
                        .bytes()
                        .filter(|byte| *byte == b'\n')
                        .count()
                        + 1;
                    violations.push(format!("{}:{line}: use {name}", file.display()));
                }
            }
        }
    }
    violations.sort();
    assert!(
        violations.is_empty(),
        "Use an editable-focus input from ui::input:\n{}",
        violations.join("\n")
    );
}
