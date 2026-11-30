//! Settings editor for the environment's resolved keybinding rules.

use std::collections::BTreeSet;

use nsh_core::{keyboard::KeyCapture, platform::Os, prelude::*};
use t3_client::{
    services::settings::{
        search::SETTINGS_SEARCH_ITEMS,
        service::SettingsWriteAccess,
        sessions::{KeybindingEdit, SettingsSessions},
    },
    view_logic::shell::keybindings::{
        self, default_keybindings, format_shortcut_label, merge_with_defaults, parse_shortcut,
        parse_when, shortcut_conflict_key,
    },
};
use t3_contracts::{
    keybindings::{
        KeybindingCommand, KeybindingShortcut, KeybindingValue, KeybindingWhen, KeybindingWhenNode,
        MAX_KEYBINDING_VALUE_LENGTH, MAX_KEYBINDING_WHEN_LENGTH, ResolvedKeybindingRule,
        STATIC_KEYBINDING_COMMANDS,
    },
    server::{ServerUpsertKeybindingInput, ServerUpsertKeybindingReplaceTarget},
};

use super::shell::{
    SettingsContext, region, settings_page_container, settings_section, use_settings,
};
use crate::{
    i18n::t,
    keys::bindings::{Keybindings, client_event, parse_native_shortcut, track_alt_graph},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        input::{clear_or_leave, escape_input},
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
    host: Os,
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
        host: os(),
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
                    .child(escape_input(
                        field("Search keybindings", "", query, || false, || {}),
                        move |input| clear_or_leave(query, input),
                    ))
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
    let shortcut = computed(move || editor_shortcut(&chord.get(), panel.platform, panel.host));
    let condition = computed(move || editor_condition(&when.get()));
    let valid = computed(move || {
        let (Ok(key), Ok(condition)) = (shortcut.get(), condition.get()) else {
            return false;
        };
        !command.with(String::is_empty)
            && replace.with(|target| {
                target.as_ref().is_none_or(|target| {
                    key != target.key.0
                        || target
                            .when
                            .as_ref()
                            .and_then(Option::as_ref)
                            .map_or("", |when| &when.0)
                            != condition.as_ref().map_or("", |when| &when.0)
                })
            })
    });
    let recording_error = signal(None::<String>);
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
        .child(escape_input(
            field(
                "Shortcut",
                "mod+shift+k",
                chord,
                move || panel.busy.get(),
                move || recording_error.set(None),
            ),
            move |_| {
                if !panel.busy.get_untracked() {
                    panel.edit.set(None);
                }
            },
        ))
        .child(recorder(chord, panel.platform, panel.host, recording_error))
        .child(escape_input(
            field(
                "When expression",
                "Always",
                when,
                move || panel.busy.get(),
                || {},
            ),
            move |_| {
                if !panel.busy.get_untracked() {
                    panel.edit.set(None);
                }
            },
        ))
        .child(
            text(move || {
                if let Some(error) = recording_error.get() {
                    return error;
                }
                let expression = match condition.get() {
                    Ok(expression) => expression,
                    Err(error) => return error,
                };
                match shortcut.get() {
                    Ok(key) => replace.with(|replace| {
                        panel.conflict(
                            &key,
                            expression.as_ref().map_or("", |when| &when.0),
                            replace.as_ref(),
                        )
                    }),
                    Err(error) if !chord.with(|key| key.trim().is_empty()) => error,
                    Err(_) => String::new(),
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
                        let (Ok(key), Ok(expression)) =
                            (shortcut.get_untracked(), condition.get_untracked())
                        else {
                            return;
                        };
                        panel.submit(upsert(
                            Target {
                                command: KeybindingCommand(command.get_untracked()),
                                key: KeybindingValue::from(key.as_str()),
                                when: expression.map(Some),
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

fn recorder(
    chord: Signal<String>,
    platform: &'static str,
    host: Os,
    error: Signal<Option<String>>,
) -> AnyElement {
    let recording = signal(false);
    // The recorder captures raw keys. Its capture claim suspends app bindings, including
    // those allowed in ordinary text fields, until recording ends.
    let capture =
        use_context::<Keybindings>().map(|keys| keys.context.focus_claim("keybindingCapture"));
    let finish = {
        let capture = capture.clone();
        move || {
            let _ = recording.try_set(false);
            if let Some(report) = &capture {
                report(false);
            }
        }
    };
    region(
        move || recording.get(),
        move |active| {
            if !active {
                let capture = capture.clone();
                return action(
                    t("Record shortcut"),
                    ButtonVariant::Outline,
                    || false,
                    move || {
                        recording.set(true);
                        error.set(None);
                        if let Some(report) = &capture {
                            report(true);
                        }
                    },
                );
            }
            let focus = element_ref();
            let attached = signal(false);
            let alt_graph = signal(false);
            let finish = finish.clone();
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
                .on_blur(finish.clone())
                .on_key_up(move |event: &nsh_core::KeyEvent| {
                    track_alt_graph(alt_graph, &mut client_event(event, false, false), false);
                })
                .on_key_down(move |event: &nsh_core::KeyEvent| {
                    let mut key = client_event(event, true, false);
                    if matches!(key.key.as_str(), "Escape" | "Esc") {
                        error.set(None);
                        finish();
                        return;
                    }
                    track_alt_graph(alt_graph, &mut key, true);
                    match record_input(&key, platform, host) {
                        Ok(Some(input)) => batch(|| {
                            error.set(None);
                            chord.set(input);
                            finish();
                        }),
                        Ok(None) => {}
                        Err(message) => {
                            chord.set(String::new());
                            error.set(Some(message));
                        }
                    }
                })
                .app_class(tw("rounded border border-primary bg-muted p-2 text-sm"))
                .child(text(t("Press shortcut")))
                .into_element()
        },
    )
}

fn record_input(
    event: &keybindings::KeyEvent,
    platform: &str,
    host: Os,
) -> Result<Option<String>, String> {
    let logical = keybindings::normalize_event_key(&event.key);
    if matches!(
        logical.as_str(),
        "alt" | "altgraph" | "control" | "meta" | "shift" | "capslock" | "fn"
    ) {
        return Ok(None);
    }
    if event.alt_graph {
        return Err(t(
            "AltGr produces text and cannot be recorded as a shortcut.",
        ));
    }

    let modifiers = event.modifiers;
    let mac = keybindings::is_mac_platform(platform);
    let mut key = logical.clone();
    if let Some(physical) = keybindings::physical_key(&event.code) {
        let base = physical.chars().next().unwrap_or_default();
        let shifted = nsh_core::keymap::shifted(base);
        let latin_letter = matches!(logical.as_bytes(), [b'a'..=b'z']);
        let layout_symbol = logical != physical && !latin_letter;
        let physical_shift = modifiers.shift && event.key == shifted.to_string();
        if modifiers.shift
            && logical == physical
            && base.is_ascii_digit()
            && matches!(host, Os::Linux | Os::MacOs)
        {
            // Shift produces this digit on the current layout. The native
            // trigger names the level-zero key, which the raw event lacks.
            return Err(t(
                "This key cannot be bound on the current keyboard layout.",
            ));
        }
        if layout_symbol || physical_shift {
            let mut logical_chars = logical.chars();
            let non_latin_letter = logical_chars.next().is_some_and(char::is_alphabetic)
                && logical_chars.next().is_none()
                && base.is_ascii_lowercase();
            // GTK and Windows can match their Latin shortcut key even when
            // the logical key is a non-Latin letter. Other layout symbols
            // need a known unshifted trigger.
            if (matches!(host, Os::Linux | Os::Windows) && !physical_shift && !non_latin_letter)
                || (matches!(host, Os::Web | Os::MacOs)
                    && !modifiers.shift
                    && !modifiers.alt
                    && matches!(logical.as_bytes(), [b'!'..=b'~']))
            {
                return Err(t(
                    "This key cannot be bound on the current keyboard layout.",
                ));
            }
            key = physical;
        }
    }
    let input = shortcut_input(&KeybindingShortcut {
        key,
        mod_key: if mac { modifiers.meta } else { modifiers.ctrl },
        ctrl_key: mac && modifiers.ctrl,
        meta_key: !mac && modifiers.meta,
        shift_key: modifiers.shift,
        alt_key: modifiers.alt,
    });
    editor_shortcut(&input, platform, host).map(Some)
}

fn editor_shortcut(input: &str, platform: &str, host: Os) -> Result<String, String> {
    let input = KeybindingValue::checked(input).map_err(|_| {
        if t3_contracts::wire::trim_js(input).is_empty() {
            t("Enter a shortcut.")
        } else {
            format!("Use at most {MAX_KEYBINDING_VALUE_LENGTH} characters for a shortcut.")
        }
    })?;
    let stroke = parse_native_shortcut(&input.0, platform, host)?;
    let canonical = stroke.to_string();
    let key = canonical.rsplit('+').next().unwrap_or_default();
    let mac = keybindings::is_mac_platform(platform);
    let mods = stroke.modifiers;
    Ok(shortcut_input(&KeybindingShortcut {
        key: match key {
            "up" => "arrowup",
            "down" => "arrowdown",
            "left" => "arrowleft",
            "right" => "arrowright",
            key => key,
        }
        .into(),
        mod_key: if mac { mods.cmd } else { mods.ctrl },
        ctrl_key: mac && mods.ctrl,
        meta_key: !mac && mods.cmd,
        shift_key: mods.shift,
        alt_key: mods.alt,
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

fn editor_condition(input: &str) -> Result<Option<KeybindingWhen>, String> {
    let input = t3_contracts::wire::trim_js(input);
    if input.is_empty() {
        return Ok(None);
    }
    let when = KeybindingWhen::checked(input).map_err(|_| {
        format!("Use at most {MAX_KEYBINDING_WHEN_LENGTH} characters for a condition.")
    })?;
    parse_when(&when.0)
        .map(|ast| Some(KeybindingWhen::from(when_input(&ast).as_str())))
        .ok_or_else(|| t("Use variables with !, &&, ||, and parentheses."))
}

fn when_input(node: &KeybindingWhenNode) -> String {
    fn write(node: &KeybindingWhenNode, min_precedence: u8, spaced: bool, out: &mut String) {
        let precedence = match node {
            KeybindingWhenNode::Or { .. } => 1,
            KeybindingWhenNode::And { .. } => 2,
            KeybindingWhenNode::Not { .. } => 3,
            KeybindingWhenNode::Identifier { .. } => 4,
        };
        let parenthesized = precedence < min_precedence;
        if parenthesized {
            out.push('(');
        }
        match node {
            KeybindingWhenNode::Identifier { name } => out.push_str(name),
            KeybindingWhenNode::Not { node } => {
                out.push('!');
                write(node, precedence, spaced, out);
            }
            KeybindingWhenNode::And { left, right } | KeybindingWhenNode::Or { left, right } => {
                write(left, precedence, spaced, out);
                if spaced {
                    out.push(' ');
                }
                out.push_str(if precedence == 2 { "&&" } else { "||" });
                if spaced {
                    out.push(' ');
                }
                write(right, precedence + 1, spaced, out);
            }
        }
        if parenthesized {
            out.push(')');
        }
    }

    let mut input = String::new();
    write(node, 0, true, &mut input);
    // A rule accepted at the wire limit must still be addressable when editing or removing it.
    if input.encode_utf16().count() > MAX_KEYBINDING_WHEN_LENGTH {
        input.clear();
        write(node, 0, false, &mut input);
    }
    input
}

fn target(rule: &ResolvedKeybindingRule) -> Target {
    let condition = condition(rule);
    Target {
        command: rule.command.clone(),
        key: KeybindingValue::from(shortcut_input(&rule.shortcut).as_str()),
        when: (!condition.is_empty()).then(|| Some(KeybindingWhen::from(condition.as_str()))),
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
    if let Some(item) = SETTINGS_SEARCH_ITEMS
        .iter()
        .find(|item| item.id.strip_prefix("keybinding-") == Some(command))
    {
        return item.title.to_owned();
    }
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
    on_edit: impl Fn() + 'static,
) -> nsh_base::Input {
    crate::ui::input::editable_input()
        .label(t(label))
        .placeholder(t(placeholder))
        .value(move || value.get())
        .on_change(move |text: &str| {
            value.set(text.to_owned());
            on_edit();
        })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::bindings::native_stroke_for;
    use nsh_core::keymap::{KeyBinding, Keymap, Keystroke, When};

    #[test]
    fn rows_use_the_typescript_command_titles() {
        for (command, expected) in [
            ("composer.dictation", "Composer: Start or Finish Dictation"),
            (
                "composer.sendAlternate",
                "Composer: Opposite Queue or Steer Action",
            ),
            (
                "composer.sendAndNewThread",
                "Composer: Send and Start New Thread",
            ),
            ("composer.sendBackground", "Composer: Start in Background"),
            ("preview.find", "Preview: Find on Page"),
            ("preview.focusUrl", "Preview: Focus URL"),
            ("thread.copyReference", "Pull Request: Copy Link or Thread"),
            (
                "thread.editQueuedMessage",
                "Queue: Edit Last Queued Message",
            ),
            (
                "thread.steerQueuedMessage",
                "Queue: Send First Queued Message",
            ),
            ("usage.period.day", "Usage: Period: Past 24h"),
            ("usage.period.week", "Usage: Period: 7 days"),
            ("usage.period.month", "Usage: Period: 30 days"),
            ("usage.period.quarter", "Usage: Period: 90 days"),
            ("view.reopenClosed", "Reopen Closed Tab"),
            ("workspace.focusNext", "Focus Next Workspace Area"),
            ("workspace.focusPrevious", "Focus Previous Workspace Area"),
        ] {
            assert_eq!(command_label(command), expected, "{command}");
        }
    }

    #[test]
    fn control_alt_records_letters_on_non_us_layouts() {
        for (layout, key, code, expected) in [
            ("AZERTY", "a", "KeyQ", "mod+alt+a"),
            ("AZERTY", "m", "Semicolon", "mod+alt+m"),
            ("QWERTZ", "z", "KeyY", "mod+alt+z"),
            ("Dvorak", "q", "KeyX", "mod+alt+q"),
            ("Cyrillic", "ф", "KeyA", "mod+alt+a"),
        ] {
            let mut raw = nsh_core::KeyEvent::default();
            raw.key = key.into();
            raw.code = code.into();
            raw.modifiers.ctrl = true;
            raw.modifiers.alt = true;
            let event = client_event(&raw, true, false);
            let shortcut = parse_shortcut(expected).expect("wire shortcut");
            assert!(
                keybindings::matches_shortcut(&event, &shortcut, "Linux"),
                "{layout}"
            );
            assert_eq!(
                record_input(&event, "Linux", Os::Linux),
                Ok(Some(expected.into())),
                "{layout}"
            );
        }
    }

    #[test]
    fn azerty_shifted_digits_do_not_record_dead_native_shortcuts() {
        for (platform, host) in [("MacIntel", Os::MacOs), ("Linux", Os::Linux)] {
            let event = keybindings::KeyEvent {
                key: "1".into(),
                code: "Digit1".into(),
                modifiers: keybindings::Modifiers {
                    meta: host == Os::MacOs,
                    ctrl: host == Os::Linux,
                    shift: true,
                    ..Default::default()
                },
                ..Default::default()
            };
            let registered = Keystroke::parse_with("mod+shift+1", host == Os::MacOs)
                .expect("a shortcut accepted by the native syntax");
            let keymap = Keymap::new(vec![KeyBinding::new(1, registered, When::Always, false)]);
            let native = Keystroke {
                key: nsh_core::keymap::Key::Char('&'),
                modifiers: registered.modifiers,
            };
            assert_eq!(keymap.find(native, true, false).fired(), None, "{host:?}");
            assert!(record_input(&event, platform, host).is_err(), "{host:?}");
        }
    }

    #[test]
    fn web_records_logical_shift_and_alt_letters() {
        for (alt, shift, expected) in [(false, true, "mod+shift+a"), (true, false, "mod+alt+a")] {
            let event = keybindings::KeyEvent {
                key: if shift { "A" } else { "a" }.into(),
                code: "KeyQ".into(),
                modifiers: keybindings::Modifiers {
                    ctrl: true,
                    alt,
                    shift,
                    ..Default::default()
                },
                ..Default::default()
            };
            assert_eq!(
                record_input(&event, "Linux", Os::Web),
                Ok(Some(expected.into()))
            );
            let shortcut = parse_shortcut(expected).expect("wire shortcut");
            assert!(keybindings::matches_shortcut(&event, &shortcut, "Linux"));
        }
    }

    #[test]
    fn recorded_shortcuts_round_trip_through_the_native_keymap() {
        use nsh_core::keymap::{Key, Modifiers as NativeModifiers};

        // These are what the backends supply for the press. In particular,
        // macOS takes the character with Option/Shift removed.
        for (platform, host, key, code, modifiers, pressed, expected) in [
            (
                "Linux",
                Os::Linux,
                "?",
                "Slash",
                NativeModifiers {
                    ctrl: true,
                    shift: true,
                    ..Default::default()
                },
                Key::Char('/'),
                "mod+shift+/",
            ),
            (
                "Linux",
                Os::Linux,
                "A",
                "KeyQ",
                NativeModifiers {
                    ctrl: true,
                    shift: true,
                    ..Default::default()
                },
                Key::Char('a'),
                "mod+shift+a",
            ),
            (
                "MacIntel",
                Os::MacOs,
                "∫",
                "KeyB",
                NativeModifiers {
                    cmd: true,
                    alt: true,
                    ..Default::default()
                },
                Key::Char('b'),
                "mod+alt+b",
            ),
            (
                "MacIntel",
                Os::MacOs,
                "Dead",
                "KeyN",
                NativeModifiers {
                    cmd: true,
                    alt: true,
                    ..Default::default()
                },
                Key::Char('n'),
                "mod+alt+n",
            ),
            (
                "Linux",
                Os::Web,
                "1",
                "Digit1",
                NativeModifiers {
                    ctrl: true,
                    shift: true,
                    ..Default::default()
                },
                Key::Char('1'),
                "mod+shift+1",
            ),
            (
                "Win32",
                Os::Windows,
                "F24",
                "F24",
                NativeModifiers {
                    ctrl: true,
                    ..Default::default()
                },
                Key::F(24),
                "mod+f24",
            ),
        ] {
            let mut raw = nsh_core::KeyEvent::default();
            raw.key = key.into();
            raw.code = code.into();
            raw.modifiers = modifiers;
            let event = client_event(&raw, true, false);
            let input = record_input(&event, platform, host)
                .expect("recordable chord")
                .expect("not a modifier");
            assert_eq!(input, expected);
            let shortcut = parse_shortcut(&input).expect("wire shortcut");
            assert!(keybindings::matches_shortcut(&event, &shortcut, platform));
            let stroke = native_stroke_for(&shortcut, platform, host).expect("registered shortcut");
            let registered = Keystroke::parse_with(&stroke, keybindings::is_mac_platform(platform))
                .expect("keymap registration");
            let keymap = Keymap::new(vec![KeyBinding::new(1, registered, When::Always, false)]);
            let native = Keystroke {
                key: pressed,
                modifiers,
            };
            assert_eq!(
                keymap.find(native, true, false).fired(),
                Some(1),
                "{event:?}"
            );
        }
    }

    #[test]
    fn recorder_rejects_a_reported_alt_graph_chord() {
        let event = keybindings::KeyEvent {
            key: "@".into(),
            code: "KeyQ".into(),
            modifiers: keybindings::Modifiers {
                ctrl: true,
                alt: true,
                ..Default::default()
            },
            alt_graph: true,
            ..Default::default()
        };
        assert!(
            record_input(&event, "Linux", Os::Linux)
                .expect_err("AltGr is refused")
                .contains("AltGr")
        );
    }

    #[test]
    fn editor_normalizes_input_and_refuses_os_shortcuts() {
        for (host, platform, shortcuts) in [
            (Os::Linux, "Linux", &["Ctrl+Q", "Alt+F4", "F11"][..]),
            (Os::Windows, "Win32", &["Ctrl+Q", "Alt+F4", "F11"][..]),
            (
                Os::MacOs,
                "MacIntel",
                &["Cmd+Q", "Cmd+H", "Cmd+Alt+H", "Cmd+M", "Ctrl+Cmd+F"][..],
            ),
        ] {
            for shortcut in shortcuts {
                assert!(
                    editor_shortcut(shortcut, platform, host)
                        .expect_err(shortcut)
                        .contains("reserved")
                );
            }
        }
        assert_eq!(
            editor_shortcut("Ctrl+B", "Linux", Os::Linux),
            Ok("mod+b".into())
        );
        assert_eq!(
            editor_shortcut("Cmd+Option+B", "MacIntel", Os::MacOs),
            Ok("mod+alt+b".into())
        );
        for shortcut in ["mod+banana", "f0", "f25", "f99"] {
            assert!(
                editor_shortcut(shortcut, "Linux", Os::Linux).is_err(),
                "{shortcut}"
            );
        }
    }
}
