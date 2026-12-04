//! CodeBlockLanguagePicker and the editable content slot of ComposerCodeBlockNodeView.

use nsh_base::rich_editor::{
    model::Node,
    state::{Decoration, TextSelection, TransactionOrigin},
    view::{NodeView, NodeViewCx},
};
use nsh_core::prelude::*;

use crate::{
    i18n::{Text, Value, t, tr},
    theme::tw,
    ui::{
        combobox::{
            AutoHighlight, ComboboxState, InputOptions, Item, Options, PopupOptions,
            autocomplete_collection, combobox, combobox_empty, combobox_item, combobox_list,
            combobox_popup, combobox_search_input,
        },
        icon::{Icon, icon_with_class},
    },
};

const LANGUAGES: &[(&str, &str)] = &[
    ("", "Plain text"),
    ("asm", "Assembly"),
    ("bash", "Bash"),
    ("c", "C"),
    ("cpp", "C++"),
    ("csharp", "C#"),
    ("css", "CSS"),
    ("dart", "Dart"),
    ("diff", "Diff"),
    ("dockerfile", "Dockerfile"),
    ("elixir", "Elixir"),
    ("go", "Go"),
    ("graphql", "GraphQL"),
    ("haskell", "Haskell"),
    ("html", "HTML"),
    ("java", "Java"),
    ("javascript", "JavaScript"),
    ("json", "JSON"),
    ("jsx", "JSX"),
    ("kotlin", "Kotlin"),
    ("lua", "Lua"),
    ("markdown", "Markdown"),
    ("php", "PHP"),
    ("powershell", "PowerShell"),
    ("python", "Python"),
    ("r", "R"),
    ("ruby", "Ruby"),
    ("rust", "Rust"),
    ("scala", "Scala"),
    ("scss", "SCSS"),
    ("sql", "SQL"),
    ("svelte", "Svelte"),
    ("swift", "Swift"),
    ("toml", "TOML"),
    ("tsx", "TSX"),
    ("typescript", "TypeScript"),
    ("vue", "Vue"),
    ("xml", "XML"),
    ("yaml", "YAML"),
    ("zig", "Zig"),
];

fn language_entry(language: &str) -> Option<(&'static str, &'static str)> {
    let id = language.to_ascii_lowercase();
    let canonical = match id.as_str() {
        "assembly" | "s" => "asm",
        "cs" => "csharp",
        "c++" => "cpp",
        "js" => "javascript",
        "md" => "markdown",
        "plaintext" | "text" | "txt" => "",
        "py" => "python",
        "rb" => "ruby",
        "rs" => "rust",
        "sh" | "shell" => "bash",
        "ts" => "typescript",
        "yml" => "yaml",
        _ => &id,
    };
    LANGUAGES.iter().copied().find(|(id, _)| *id == canonical)
}

fn language_of(info: &str) -> &str {
    info.split_whitespace().next().unwrap_or_default()
}

fn replaced_language(info: &str, next: &str) -> String {
    let trimmed = info.trim_start();
    let leading = &info[..info.len() - trimmed.len()];
    let rest = &trimmed[language_of(info).len()..];
    if !next.is_empty() {
        format!("{leading}{next}{rest}")
    } else if !rest.trim().is_empty() {
        format!("{leading}text{rest}")
    } else {
        String::new()
    }
}

fn info_string(node: &Node) -> &str {
    node.attrs()
        .get("language")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
}

#[derive(Clone)]
pub(super) struct CodeBlockDisabled(pub Prop<bool>);

pub(super) struct CodeBlockView;

impl NodeView for CodeBlockView {
    fn create(&self, cx: &NodeViewCx, _: &Node) -> AnyElement {
        let node = cx.node();
        let disabled = use_context::<CodeBlockDisabled>();
        let current = computed(move || {
            node.with(|node| {
                let language = language_of(info_string(node));
                language_entry(language).map_or_else(
                    || (language.to_owned(), language.to_owned()),
                    |(id, label)| (id.to_owned(), t(label)),
                )
            })
        });
        let session = cx.session.clone();
        let pos = cx.get_pos();
        let picker = language_picker(current, disabled, move |language| {
            if !session.is_editable() {
                return;
            }
            let Some(pos) = pos() else { return };
            let doc = session.state();
            let Some(node) = doc
                .doc()
                .node_at(pos)
                .filter(|node| node.ty().name() == "codeBlock")
            else {
                return;
            };
            let info = replaced_language(info_string(&node), language);
            let mut change = doc.tr();
            if change
                .set_node_attribute(pos, "language", serde_json::Value::String(info))
                .is_ok()
            {
                change.set_origin(TransactionOrigin::User);
                change.set_selection(TextSelection::create(
                    change.doc(),
                    pos + node.node_size() - 1,
                    None,
                ));
                if session.dispatch(change).is_ok() {
                    session.focus();
                }
            }
        });
        view()
            .app_class(tw(
                "flex min-w-0 flex-col rounded-lg border border-border bg-(--code-background)",
            ))
            .child(
                view()
                    .app_class(tw("flex items-start px-2 pt-1"))
                    .child(picker),
            )
            .child(
                view()
                    .app_class(tw("min-w-0 px-3 pb-2 pt-1"))
                    .child(cx.take_content()),
            )
            .into_element()
    }

    fn update(&self, _: &Node, _: &[Decoration]) -> bool {
        true
    }

    fn editable_content_slot(&self) -> bool {
        true
    }
}

fn language_picker(
    current: Memo<(String, String)>,
    disabled: Option<CodeBlockDisabled>,
    on_change: impl Fn(&str) + 'static,
) -> impl IntoElement {
    let search = signal(String::new());
    let picker = ComboboxState::new(
        move || {
            let (id, label) = current.get();
            let query = search.with(|query| query.trim().to_lowercase());
            let other = (!LANGUAGES.iter().any(|(language, _)| *language == id))
                .then_some((id.as_str(), label.as_str()));
            other
                .into_iter()
                .chain(LANGUAGES.iter().copied())
                .filter(|(id, label)| id.contains(&query) || label.to_lowercase().contains(&query))
                .map(|(id, label)| Item::new(id.to_owned(), Text::from(label.to_owned())))
                .collect()
        },
        Options {
            filter: false,
            auto_highlight: AutoHighlight::Always,
            ..Default::default()
        },
    );
    effect(move || {
        picker
            .value
            .set(vec![current.with(|(id, _)| id.clone().into())]);
        let next = disabled.as_ref().is_some_and(|disabled| disabled.0.get());
        if next {
            picker.set_open(false);
        }
        picker.disabled.set(next);
    });
    picker.on_query_change(move |value| {
        picker.query.set(value.clone());
        search.set(value);
    });
    picker.on_value_change(move |value| {
        if let Some(value) = value.first() {
            on_change(value);
        }
    });
    let anchor = element_ref();
    combobox(picker, move |picker| {
        view()
            .child(
                nsh_base::button()
                    .element_ref(&anchor)
                    .accessibility_label(move || {
                        Some(tr("Code language: {language}", &[("language", Value::Text(
                            current.with(|(_, label)| label.clone()),
                        ))]).into())
                    })
                    .disabled(picker.disabled)
                    .on_press(move || {
                        picker.set_open(!picker.open.get_untracked());
                        picker.input.focus();
                    })
                    .app_class(tw("flex min-w-0 items-center gap-1 rounded-md px-1.5 py-0.5 text-xs hover:bg-accent"))
                    .child(icon_with_class(Icon::FileCode, "size-3.5"))
                    .child(text(move || current.with(|(_, label)| SharedString::from(label.clone()))))
                    .child(icon_with_class(Icon::ChevronDown, "size-3 opacity-60")),
            )
            .child(combobox_popup(picker, PopupOptions {anchor: Some(anchor), ..Default::default()}, move || {
                let mut search = InputOptions::new("Search languages");
                search.placeholder = "Search languages".into();
                search.auto_focus = true;
                view()
                    .app_class(tw("flex w-56 max-w-full flex-col"))
                    .child(combobox_search_input(picker, search))
                    .child(combobox_empty(picker, "No matching languages."))
                    .child(combobox_list(picker, "Search languages", autocomplete_collection(picker, move |item| {
                        combobox_item(picker, item, false,
                            view()
                                .app_class(tw("flex min-w-0 flex-1 items-center gap-2"))
                                .child(icon_with_class(Icon::FileCode, "size-3.5"))
                                .child(text(move || item.with(|item| item.as_ref().map_or(SharedString::from(""), |item| item.label.resolve()))))
                                .child(when(move || item.with(|item| item.as_ref().is_some_and(|item|
                                    picker.value.with(|selected| selected.contains(&item.value))
                                )), move || icon_with_class(Icon::Check, "ms-auto size-3.5"))),
                        )
                    })))
            }))
    })
}
