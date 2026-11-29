//! Settings editor for the environment's resolved keybinding rules.

use std::collections::BTreeSet;

use nsh_core::{keyboard::KeyCapture, prelude::*};
use t3_client::{
    services::settings::{
        service::SettingsWriteAccess,
        sessions::{KeybindingEdit, SettingsSessions},
    },
    view_logic::shell::keybindings::{
        self, default_keybindings, format_shortcut_label, merge_with_defaults, parse_shortcut,
        parse_when, shortcut_conflict_key, shortcut_key_from_event,
    },
};
use t3_contracts::{
    base_schemas::TrimmedNonEmptyString,
    keybindings::{
        KeybindingCommand, KeybindingShortcut, KeybindingWhenNode, ResolvedKeybindingRule,
        STATIC_KEYBINDING_COMMANDS,
    },
    server::{ServerUpsertKeybindingInput, ServerUpsertKeybindingReplaceTarget},
};

use super::shell::{
    SettingsContext, region, settings_page_container, settings_section, use_settings,
};
use crate::{
    i18n::t,
    keys::bindings::{Keybindings, client_event},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        select::{SelectItem, SelectProps, Value, select},
    },
};

type Target = ServerUpsertKeybindingReplaceTarget;

#[derive(Clone, PartialEq)]
enum Editor {
    Add,
    Edit(Target),
}

#[derive(Clone, Copy)]
struct Panel {
    context: SettingsContext,
    sessions: Stored<Option<SettingsSessions>>,
    rows: Memo<Vec<ResolvedKeybindingRule>>,
    defaults: Stored<Vec<ResolvedKeybindingRule>>,
    edit: Signal<Option<Editor>>,
    busy: Signal<bool>,
    error: Signal<Option<String>>,
    platform: &'static str,
}

impl Panel {
    fn unavailable(self) -> bool {
        self.busy.get() || self.context.write_access() != SettingsWriteAccess::Writable
    }

    fn submit(self, edit: KeybindingEdit) {
        if untracked(|| self.unavailable()) {
            return;
        }
        let (Some(sessions), Some(view)) = (self.sessions.get(), untracked(|| self.context.view()))
        else {
            return;
        };
        let write = sessions.edit_keybinding(&view, edit);
        self.busy.set(true);
        self.error.set(None);
        self.context.spawn(async move {
            let result = write.await;
            batch(|| {
                self.busy.set(false);
                match result {
                    Ok(()) => self.edit.set(None),
                    Err(error) => self.error.set(Some(error.to_string())),
                }
            });
        });
    }

    fn conflict(self, key: &str, when: &str, excluded: Option<&Target>) -> String {
        let Some(shortcut) = parse_shortcut(key) else {
            return String::new();
        };
        let chord = shortcut_conflict_key(&shortcut, self.platform);
        let conflicts = self.rows.with(|rows| {
            rows.iter()
                .filter(|row| {
                    shortcut_conflict_key(&row.shortcut, self.platform) == chord
                        && excluded.is_none_or(|excluded| target(row) != *excluded)
                        && (when.is_empty() || condition(row).is_empty() || condition(row) == when)
                })
                .map(|row| command_label(&row.command.0))
                .collect::<BTreeSet<_>>()
        });
        if conflicts.is_empty() {
            String::new()
        } else {
            format!(
                "Conflicts with {}.",
                conflicts.into_iter().collect::<Vec<_>>().join(", ")
            )
        }
    }
}

pub fn screen() -> AnyElement {
    let context = use_settings();
    let rows = computed(move || {
        let view = context.view();
        let config = view
            .as_ref()
            .and_then(|view| view.selected.representative.as_ref())
            .and_then(|environment| environment.config.as_ref());
        let mut rows = merge_with_defaults(config.map_or(&[], |config| &config.keybindings.0));
        rows.sort_by_cached_key(|row| {
            (
                row.command.0.clone(),
                shortcut_input(&row.shortcut),
                condition(row),
            )
        });
        rows.dedup_by(|left, right| target(left) == target(right));
        rows
    });
    let panel = Panel {
        context,
        sessions: stored(use_context::<SettingsSessions>()),
        rows,
        defaults: stored(default_keybindings()),
        edit: signal(None),
        busy: signal(false),
        error: signal(None),
        platform: if apple_keys() { "MacIntel" } else { "Linux" },
    };
    let query = signal(String::new());
    effect(move || {
        if context.target_id().starts_with("keybinding-") {
            query.set(String::new());
        }
    });
    let visible = computed(move || {
        rows.with(|rows| {
            let query = query.get().trim().to_lowercase();
            rows.iter()
                .filter(|row| {
                    query.is_empty()
                        || [
                            &row.command.0,
                            &command_label(&row.command.0),
                            &shortcut_input(&row.shortcut),
                            &condition(row),
                        ]
                        .iter()
                        .any(|value| value.to_lowercase().contains(&query))
                })
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    settings_page_container(
        view()
            .app_class(tw("flex flex-col gap-5"))
            .child(settings_section(
                "keybindings",
                "Keybindings".into(),
                view()
                    .app_class(tw("flex flex-col gap-2 p-3 sm:flex-row"))
                    .child(field("Search keybindings", "", query, || false))
                    .child(action(
                        t("Add keybinding"),
                        ButtonVariant::Outline,
                        move || panel.unavailable() || panel.edit.with(Option::is_some),
                        move || panel.edit.set(Some(Editor::Add)),
                    )),
            ))
            .child(
                text(move || match context.write_access() {
                    SettingsWriteAccess::Writable => String::new(),
                    _ if context
                        .view()
                        .is_none_or(|v| v.selected.connected.is_empty()) =>
                    {
                        t("Connect an environment to change keybindings.")
                    }
                    _ => t("This connection can view keybindings but cannot change them."),
                })
                .app_class(tw("text-xs text-muted-foreground")),
            )
            .child(
                text(move || panel.error.get().unwrap_or_default())
                    .app_class(tw("text-sm text-destructive")),
            )
            .child(region(
                move || panel.edit.get(),
                move |edit| edit.map(|edit| editor(panel, edit)),
            ))
            .child(region(
                move || visible.get(),
                move |rows| {
                    if rows.is_empty() {
                        return text(t("No keybindings match your search.")).into_element();
                    }
                    let mut seen = BTreeSet::new();
                    super::shell::settings_group(view().children(rows.into_iter().map(|row| {
                        let first = seen.insert(row.command.0.clone());
                        binding_row(panel, row, first)
                    })))
                    .into_element()
                },
            )),
    )
    .into_element()
}

fn binding_row(panel: Panel, row: ResolvedKeybindingRule, first: bool) -> AnyElement {
    let current = target(&row);
    let when = condition(&row);
    let label = command_label(&row.command.0);
    let displayed = format_shortcut_label(&row.shortcut, panel.platform);
    let conflict = panel.conflict(&current.key.0, &when, Some(&current));
    let default = panel.defaults.with(|defaults| {
        defaults
            .iter()
            .find(|rule| target(rule) == current)
            .or_else(|| {
                defaults
                    .iter()
                    .find(|rule| rule.command == row.command && condition(rule) == when)
            })
            .or_else(|| defaults.iter().find(|rule| rule.command == row.command))
            .map(target)
    });
    let is_custom = default.as_ref() != Some(&current);
    let reset = current.clone();
    let remove = current.clone();
    let anchor = format!("keybinding-{}", row.command.0);
    let anchor_ref = element_ref();
    view()
        .element_ref(&anchor_ref)
        .on_layout(move |_: &Bounds<Points>| {
            if first && untracked(|| panel.context.target_id()) == anchor {
                anchor_ref.reveal(
                    nsh_core::RevealOptions::default().vertical(nsh_core::ScrollAlignment::Center),
                );
                panel.context.clear_target();
            }
        })
        .app_class(tw(
            "flex flex-col gap-2 border-b border-border/50 p-3 sm:flex-row sm:items-center",
        ))
        .child(
            view()
                .app_class(tw("min-w-0 flex-1"))
                .child(text(label.clone()).app_class(tw("text-sm font-medium")))
                .child(
                    text(if when.is_empty() { t("Always") } else { when })
                        .app_class(tw("text-xs text-muted-foreground")),
                )
                .child(
                    (!conflict.is_empty())
                        .then(|| text(conflict).app_class(tw("text-xs text-warning"))),
                ),
        )
        .child(
            view()
                .app_class(tw("flex flex-row flex-wrap items-center gap-2"))
                .child(button(
                    ButtonContent::Custom {
                        label: format!("Edit {label} shortcut"),
                        child: text(displayed)
                            .app_class(tw("font-mono text-xs"))
                            .into_element(),
                    },
                    ButtonVariant::Outline,
                    ButtonSize::Sm,
                    move || panel.unavailable(),
                    move || panel.edit.set(Some(Editor::Edit(current.clone()))),
                ))
                .child(default.filter(|_| is_custom).map(|default| {
                    action(
                        t("Reset to default"),
                        ButtonVariant::GhostMuted,
                        move || panel.unavailable(),
                        move || panel.submit(upsert(default.clone(), Some(reset.clone()))),
                    )
                }))
                .child(is_custom.then(|| {
                    action(
                        t("Remove"),
                        ButtonVariant::GhostMuted,
                        move || panel.unavailable(),
                        move || panel.submit(KeybindingEdit::Remove(remove.clone())),
                    )
                })),
        )
        .into_element()
}

fn editor(panel: Panel, edit: Editor) -> AnyElement {
    let replace = match edit {
        Editor::Add => None,
        Editor::Edit(target) => Some(target),
    };
    let command = signal(
        replace
            .as_ref()
            .map_or(String::new(), |target| target.command.0.clone()),
    );
    let chord = signal(
        replace
            .as_ref()
            .map_or(String::new(), |target| target.key.0.clone()),
    );
    let when = signal(
        replace
            .as_ref()
            .and_then(|target| target.when.clone().flatten())
            .map_or(String::new(), |when| when.0),
    );
    let replace = stored(replace);
    let valid = computed(move || {
        let key = chord.get();
        let condition = when.get();
        let command = command.get();
        parse_shortcut(key.trim()).is_some()
            && (condition.trim().is_empty() || parse_when(condition.trim()).is_some())
            && !command.is_empty()
            && replace.with(|target| {
                target.as_ref().is_none_or(|target| {
                    key != target.key.0
                        || target
                            .when
                            .as_ref()
                            .and_then(Option::as_ref)
                            .map_or("", |when| &when.0)
                            != condition
                })
            })
    });
    let editor_ref = element_ref();
    let revealed = signal(false);
    let command_picker = replace.with(|replace| replace.is_none()).then(|| {
        let commands = panel.rows.with(|rows| {
            STATIC_KEYBINDING_COMMANDS
                .iter()
                .copied()
                .chain(rows.iter().map(|row| row.command.0.as_str()))
                .map(|value| (command_label(value), value.to_owned()))
                .collect::<BTreeSet<_>>()
        });
        select(
            SelectProps {
                items: commands
                    .into_iter()
                    .map(|(label, value)| SelectItem::new(value, label))
                    .collect::<Vec<_>>()
                    .into(),
                value: Prop::bind(move || {
                    Value::Controlled(
                        (!command.with(String::is_empty)).then(|| command.get().into()),
                    )
                }),
                ..SelectProps::new("Command")
            },
            move |value| command.set(value.map_or(String::new(), |value| value.to_string())),
        )
    });
    view()
        .element_ref(&editor_ref)
        .on_layout(move |_: &Bounds<Points>| {
            if !revealed.get_untracked() {
                revealed.set(true);
                editor_ref.reveal(
                    nsh_core::RevealOptions::default().vertical(nsh_core::ScrollAlignment::Nearest),
                );
            }
        })
        .app_class(tw(
            "flex flex-col gap-2 rounded-xl border border-border bg-card p-3",
        ))
        .child(text(move || {
            if command.with(String::is_empty) {
                t("New keybinding")
            } else {
                command_label(&command.get())
            }
        }))
        .child(command_picker)
        .child(field("Shortcut", "mod+shift+k", chord, move || {
            panel.busy.get()
        }))
        .child(recorder(chord, panel.platform))
        .child(field("When expression", "Always", when, move || {
            panel.busy.get()
        }))
        .child(
            text(move || {
                let expression = when.get();
                if !expression.trim().is_empty() && parse_when(expression.trim()).is_none() {
                    t("Use variables with !, &&, ||, and parentheses.")
                } else {
                    let expression = parse_when(expression.trim())
                        .as_ref()
                        .map_or(String::new(), when_input);
                    replace.with(|replace| {
                        panel.conflict(chord.get().trim(), &expression, replace.as_ref())
                    })
                }
            })
            .app_class(tw("text-xs text-warning")),
        )
        .child(
            view()
                .app_class(tw("flex flex-row flex-wrap gap-2"))
                .child(action(
                    t("Save"),
                    ButtonVariant::Default,
                    move || panel.unavailable() || !valid.get(),
                    move || {
                        if !valid.get_untracked() {
                            return;
                        }
                        let expression = parse_when(when.get_untracked().trim())
                            .as_ref()
                            .map(when_input);
                        panel.submit(upsert(
                            Target {
                                command: KeybindingCommand(command.get_untracked()),
                                key: TrimmedNonEmptyString(chord.get_untracked().trim().to_owned()),
                                when: expression.map(|when| Some(TrimmedNonEmptyString(when))),
                            },
                            replace.get(),
                        ));
                    },
                ))
                .child(action(
                    t("Cancel"),
                    ButtonVariant::GhostMuted,
                    move || panel.busy.get(),
                    move || panel.edit.set(None),
                )),
        )
        .into_element()
}

fn recorder(chord: Signal<String>, platform: &'static str) -> AnyElement {
    let recording = signal(false);
    let keys = use_context::<Keybindings>().map(|keys| keys.context);
    let release_capture = move || {
        if let Some(keys) = keys
            && untracked(|| keys.values.try_get())
                .is_some_and(|context| context.get("keybindingCapture"))
        {
            keys.set("keybindingCapture", false);
        }
    };
    let finish = move || {
        let _ = recording.try_set(false);
        release_capture();
    };
    cleanup(release_capture);
    region(
        move || recording.get(),
        move |active| {
            if !active {
                return action(
                    t("Record shortcut"),
                    ButtonVariant::Outline,
                    || false,
                    move || {
                        recording.set(true);
                        if let Some(keys) = keys {
                            keys.set("keybindingCapture", true);
                        }
                    },
                );
            }
            let focus = element_ref();
            let attached = signal(false);
            view()
                .focusable(true)
                .element_ref(&focus)
                .role(AccessibilityRole::Group)
                .label(t("Press shortcut"))
                .capture_keys(KeyCapture::All)
                .on_layout(move |_: &Bounds<Points>| {
                    if !attached.get_untracked() {
                        attached.set(true);
                        focus.focus();
                    }
                })
                .on_blur(finish)
                .on_key_down(move |event: &nsh_core::KeyEvent| {
                    let key = client_event(event, true, false);
                    if keybindings::normalize_event_key(&key.key) == "escape" {
                        finish();
                    } else if let Some(input) = record_input(&key, platform) {
                        batch(|| {
                            chord.set(input);
                            finish();
                        });
                    }
                })
                .app_class(tw("rounded border border-primary bg-muted p-2 text-sm"))
                .child(text(t("Press shortcut")))
                .into_element()
        },
    )
}

fn record_input(event: &keybindings::KeyEvent, platform: &str) -> Option<String> {
    let physical = shortcut_key_from_event(event);
    let layout = keybindings::normalize_event_key(&event.key);
    let shifted = "~!@#$%^&*()_+{}|:\"<>?";
    let bare = "`1234567890-=[]\\;',./";
    let us_shift = event.modifiers.shift
        && shifted
            .chars()
            .zip(bare.chars())
            .any(|(symbol, key)| layout == symbol.to_string() && physical == key.to_string());
    let key = if layout.chars().count() == 1 && !event.modifiers.alt && !us_shift {
        layout
    } else {
        physical
    };
    let function = key.strip_prefix('f').is_some_and(|number| {
        (1..=2).contains(&number.len()) && number.bytes().all(|byte| byte.is_ascii_digit())
    });
    if key.chars().count() != 1
        && !function
        && !matches!(
            key.as_str(),
            "enter"
                | "tab"
                | "backspace"
                | "delete"
                | "home"
                | "end"
                | "pageup"
                | "pagedown"
                | "arrowup"
                | "arrowdown"
                | "arrowleft"
                | "arrowright"
        )
    {
        return None;
    }
    let mac = keybindings::is_mac_platform(platform);
    let modifiers = event.modifiers;
    Some(shortcut_input(&KeybindingShortcut {
        key,
        mod_key: if mac { modifiers.meta } else { modifiers.ctrl },
        ctrl_key: mac && modifiers.ctrl,
        meta_key: !mac && modifiers.meta,
        shift_key: modifiers.shift,
        alt_key: modifiers.alt,
    }))
}

fn shortcut_input(shortcut: &KeybindingShortcut) -> String {
    let mut parts = Vec::new();
    for (active, name) in [
        (shortcut.mod_key, "mod"),
        (shortcut.meta_key, "meta"),
        (shortcut.ctrl_key, "ctrl"),
        (shortcut.alt_key, "alt"),
        (shortcut.shift_key, "shift"),
    ] {
        if active {
            parts.push(name);
        }
    }
    parts.push(match shortcut.key.as_str() {
        " " => "space",
        "escape" => "esc",
        key => key,
    });
    parts.join("+")
}

fn condition(rule: &ResolvedKeybindingRule) -> String {
    rule.when_ast
        .as_ref()
        .and_then(Option::as_ref)
        .map_or(String::new(), when_input)
}

fn when_input(node: &KeybindingWhenNode) -> String {
    fn operand(node: &KeybindingWhenNode) -> String {
        match node {
            KeybindingWhenNode::And { .. } | KeybindingWhenNode::Or { .. } => {
                format!("({})", when_input(node))
            }
            _ => when_input(node),
        }
    }
    match node {
        KeybindingWhenNode::Identifier { name } => name.clone(),
        KeybindingWhenNode::Not { node } => format!("!{}", operand(node)),
        KeybindingWhenNode::And { left, right } => {
            format!("{} && {}", operand(left), operand(right))
        }
        KeybindingWhenNode::Or { left, right } => {
            format!("{} || {}", operand(left), operand(right))
        }
    }
}

fn target(rule: &ResolvedKeybindingRule) -> Target {
    let condition = condition(rule);
    Target {
        command: rule.command.clone(),
        key: TrimmedNonEmptyString(shortcut_input(&rule.shortcut)),
        when: (!condition.is_empty()).then_some(Some(TrimmedNonEmptyString(condition))),
    }
}

fn upsert(target: Target, replace: Option<Target>) -> KeybindingEdit {
    KeybindingEdit::Upsert(ServerUpsertKeybindingInput {
        key: target.key,
        command: target.command,
        when: target.when,
        replace: replace.map(Some),
    })
}

fn command_label(command: &str) -> String {
    fn words(segment: &str) -> String {
        let mut label = String::new();
        for (index, character) in segment.chars().enumerate() {
            if character.is_uppercase() || character == '-' {
                label.push(' ');
            }
            if character != '-' {
                if index == 0 {
                    label.extend(character.to_uppercase());
                } else {
                    label.push(character);
                }
            }
        }
        label
    }
    if let Some(script) = command
        .strip_prefix("script.")
        .and_then(|rest| rest.strip_suffix(".run"))
    {
        return format!("Run Script: {}", words(script));
    }
    command.split('.').map(words).collect::<Vec<_>>().join(": ")
}

fn field(
    label: &'static str,
    placeholder: &'static str,
    value: Signal<String>,
    disabled: impl Fn() -> bool + 'static,
) -> impl IntoElement {
    nsh_base::input()
        .label(t(label))
        .placeholder(t(placeholder))
        .value(move || value.get())
        .on_change(move |text: &str| value.set(text.to_owned()))
        .disabled(disabled)
        .app_class(tw(
            "h-8 min-w-0 flex-1 rounded-lg border border-input bg-background px-2 text-sm",
        ))
}

fn action(
    label: String,
    variant: ButtonVariant,
    disabled: impl Fn() -> bool + 'static,
    on_press: impl Fn() + 'static,
) -> AnyElement {
    button(
        ButtonContent::Label(label),
        variant,
        ButtonSize::Sm,
        disabled,
        on_press,
    )
    .into_element()
}
