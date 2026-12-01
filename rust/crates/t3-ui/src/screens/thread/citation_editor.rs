//! The composer owns the edit even if its inline chip is remounted.
use std::rc::Rc;

use futures::StreamExt;
use nsh_core::prelude::*;
use t3_client::{
    operations::ComposerDispatchMode,
    platform::Platform,
    thread_views::{
        composer::{
            citation_comments::{
                CitationEdit, CitationInsertedSpaces, ComposerCitationCommentContext,
            },
            citations,
            draft_service::ComposerDraftService,
        },
        document::{AtomKind, collapse_cursor, collect_atoms, utf16_byte_offset, utf16_len},
    },
    types::ThreadKey,
};
use t3_contracts::assistant_citations::{ASSISTANT_CITATION_MAX_COMMENT_LENGTH, AssistantCitation};

use super::citations::{ThreadCitations, source_thread};
use crate::{
    i18n::{Value, t, tr},
    runtime::tasks::watch,
    screens::composer::{
        drafts::ComposerDrafts,
        editor::{ComposerEditor, ComposerSnapshot},
    },
    theme::tw,
    ui::button::{ButtonContent, ButtonSize, ButtonVariant, button},
};

type EditCitationAction = dyn Fn(usize, &str);

#[derive(Clone)]
pub(in crate::screens) struct EditCitation(pub Rc<EditCitationAction>);
type Submit = Rc<dyn Fn(ComposerSnapshot, ComposerDispatchMode) -> bool>;

pub(super) fn composer_citation_editor<P: Platform + Clone + 'static>(
    service: Rc<ComposerDraftService<P>>,
    key: ThreadKey,
    drafts: ComposerDrafts,
    editor: ComposerEditor,
    allowed: Memo<bool>,
    submit: Submit,
    anchor: ElementRef,
) -> AnyElement {
    let comments = ComposerCitationCommentContext::new(service.clone(), key.clone());
    let mut changes = comments.changes();
    let active = signal(None::<String>);
    let draft = signal(String::new());
    let opened_prompt = stored(None::<(String, Rc<str>)>);
    let focus = element_ref();
    {
        let comments = comments.clone();
        watch(async move {
            while changes.next().await.is_some() {
                let open = comments.snapshot();
                let next = open.as_ref().map(|open| open.key.clone());
                if active.get_untracked() == next {
                    continue;
                }
                if let Some(open) = open {
                    draft.set(
                        open.draft
                            .clone()
                            .or_else(|| open.citation.comment.clone().flatten())
                            .unwrap_or_default(),
                    );
                }
                active.set(next);
            }
        });
    }

    let open = {
        let comments = comments.clone();
        let service = service.clone();
        let key = key.clone();
        let editor = editor.clone();
        Rc::new(
            move |start: usize, inserted: Option<CitationInsertedSpaces>| {
                let view = service.view(&key);
                let token = start.to_string();
                if comments.open(token, start, None, inserted).is_err() {
                    return false;
                }
                opened_prompt.replace(Some((view.draft_key.clone(), view.prompt.clone())));
                let _ = editor.sync(&view.prompt, view.cursor);
                true
            },
        )
    };
    let edit = {
        let open = open.clone();
        let editor = editor.clone();
        let service = service.clone();
        let key = key.clone();
        move |pos: usize, source: &str| {
            if !allowed.get_untracked() {
                return;
            }
            let map = editor.read_map();
            let Some(run) = map.runs.iter().find(|run| {
                run.pm_pos == pos && run.node_name.as_deref() == Some("composer-citation")
            }) else {
                return;
            };
            if citation_source(&map.value, run.md_start, source).is_none() {
                return;
            }
            let snapshot = editor.read_snapshot();
            if service
                .set_prompt(&key, snapshot.value, snapshot.cursor)
                .is_ok()
            {
                open(run.md_start, None);
            }
        }
    };
    provide_context(EditCitation(Rc::new(edit)));

    if let Some(citations) = ThreadCitations::for_thread(&key) {
        let editor = editor.clone();
        let service = service.clone();
        let key = key.clone();
        citations.insert.replace(Some(Rc::new(move |citation| {
            if !allowed.get_untracked() || source_thread(citation) != key {
                return false;
            }
            let snapshot = editor.read_snapshot();
            let Some((edit, start, spaces)) = insert_at_cursor(&snapshot, citation) else {
                return false;
            };
            if service.set_prompt(&key, edit.prompt, edit.cursor).is_err() {
                return false;
            }
            open(start, Some(spaces))
        })));
        cleanup(move || {
            citations.insert.try_with(|insert| insert.take());
        });
    }

    // If a controlled prompt/draft replacement won the race, the offset may now
    // name an identical chip inserted by a different edit. Close the old editor.
    let check = {
        let service = service.clone();
        let key = key.clone();
        move || {
            let view = service.view(&key);
            opened_prompt.with(|opened| {
                opened.as_ref().is_some_and(|(draft_key, prompt)| {
                    &view.draft_key == draft_key && &view.prompt == prompt
                })
            })
        }
    };
    let check = Rc::new(check);
    let apply = {
        let editor = editor.clone();
        move |edit: CitationEdit, restore: bool| {
            if editor.sync(&edit.prompt, edit.cursor).is_ok() && restore {
                let _ = editor.focus_at(edit.cursor);
            }
        }
    };
    let finish = {
        let comments = comments.clone();
        let check = check.clone();
        let editor = editor.clone();
        let apply = apply.clone();
        Rc::new(move |action: CommentAction| {
            let Some(open) = comments.snapshot() else {
                return;
            };
            if !check() {
                let _ = comments.dismiss(&open.key, "escape-key");
                return;
            }
            match action {
                CommentAction::Save | CommentAction::Send => {
                    let comment = draft.get_untracked();
                    if let Ok(edit) = comments.save(&open.key, &comment) {
                        apply(edit, true);
                        if action == CommentAction::Send {
                            submit(editor.read_snapshot(), ComposerDispatchMode::Auto);
                        }
                    }
                }
                CommentAction::Cancel => {
                    if let Ok(edit) = comments.cancel(&open.key) {
                        if let Some(edit) = edit {
                            apply(edit, true);
                        } else {
                            editor.focus();
                        }
                    }
                }
                CommentAction::Outside => {
                    if matches!(comments.dismiss(&open.key, "outside-press"), Ok(true)) {
                        let view = service.view(&key);
                        let _ = editor.sync(&view.prompt, view.cursor);
                    }
                }
            }
        })
    };
    {
        let comments = comments.clone();
        effect(move || {
            drafts.view.get();
            if let Some(open) = comments.snapshot()
                && !check()
            {
                let _ = comments.dismiss(&open.key, "escape-key");
            }
        });
    }
    let focused = signal(false);
    {
        let finish = finish.clone();
        effect(move || {
            if active.get().is_some() && focused.get() {
                let keys = KeyOptions {
                    when: nsh_core::keymap::When::Always,
                    for_focus: true,
                    ..Default::default()
                };
                for (key, action) in [
                    ("escape", CommentAction::Cancel),
                    ("enter", CommentAction::Save),
                    ("ctrl+enter", CommentAction::Send),
                    ("cmd+enter", CommentAction::Send),
                ] {
                    let finish = finish.clone();
                    on_key_with(key, keys, move |_| finish(action));
                }
            }
        });
    }
    effect(move || {
        if active.get().is_some() {
            after_answer(move || {
                focus.focus();
                let end = utf16_len(&draft.get_untracked()) as u32;
                focus.set_selection(end, end);
            });
        }
    });

    let too_long = move || utf16_len(&draft.get()) > ASSISTANT_CITATION_MAX_COMMENT_LENGTH;
    dynamic(move || {
        let token = active.get()?;
        // Draft text and validation are reactive props so typing keeps the same native field.
        Some(untracked(|| {
            let finish_outside = finish.clone();
            let finish_escape = finish.clone();
            let cancel = finish.clone();
            let save = finish.clone();
            let field = comments.clone();
            overlay()
                .anchor_content(&anchor)
                .placement(Placement::Top)
                .align(Align::Start)
                .margin(px(8.0))
                .offset(px(6.0))
                .on_press_outside(move |_: &Point<Points>| finish_outside(CommentAction::Outside))
                .on_cancel(move || finish_escape(CommentAction::Cancel))
                .child(
                    view()
                        .test_id("citation-comment-editor")
                        .label(t("Edit citation comment"))
                        .app_class(tw("z-[130] w-80 max-w-full rounded-lg border bg-popover p-2 text-popover-foreground shadow-md"))
                        .child(crate::ui::input::editable_input()
                            .test_id("citation-comment-input")
                            .element_ref(&focus)
                            .multiline(true)
                            .label(t("Comment on selected text"))
                            .placeholder(t("Add an optional comment..."))
                            .accessibility_description(t("Enter to save the citation comment; Command/Ctrl+Enter to save and send; Shift+Enter for a new line."))
                            .app_class(tw("min-h-16 w-full bg-transparent px-1 py-1.5 text-sm"))
                            .value(move || draft.get())
                            .on_focus(move || focused.set(true))
                            .on_blur(move || focused.set(false))
                            .on_change(move |value: &str| {
                                if field.draft_changed(&token, value.to_owned()).is_ok() {
                                    draft.set(value.to_owned());
                                }
                            }))
                        .child(when(too_long, move || {
                            text(tr(
                                "Comments can contain up to {count} characters.",
                                &[("count", Value::Text(crate::i18n::formats().decimal(ASSISTANT_CITATION_MAX_COMMENT_LENGTH as f64)))],
                            ))
                            .role(AccessibilityRole::Alert)
                            .app_class(tw("pt-1 text-xs text-destructive"))
                        }))
                        .child(view().app_class(tw("mt-2 flex flex-row justify-end gap-2"))
                            .child(button(
                                ButtonContent::Label(t("Cancel")),
                                ButtonVariant::Outline,
                                ButtonSize::Xs,
                                || false,
                                move || cancel(CommentAction::Cancel),
                            ))
                            .child(when(too_long, || {
                                button(ButtonContent::Label(t("Shorten comment")), ButtonVariant::Default, ButtonSize::Xs, || true, || {})
                            }))
                            .child(when(move || !too_long(), move || {
                                let save = save.clone();
                                button(ButtonContent::Label(t("Save")), ButtonVariant::Default, ButtonSize::Xs, || false,
                                    move || save(CommentAction::Save))
                            }))))
        }))
    }).into_element()
}

fn citation_source<'a>(prompt: &'a str, start: usize, source: &str) -> Option<&'a str> {
    let from = utf16_byte_offset(prompt, start)?;
    prompt.get(from..)?.strip_prefix(source)
}

fn insert_at_cursor(
    snapshot: &ComposerSnapshot,
    citation: &AssistantCitation,
) -> Option<(CitationEdit, usize, CitationInsertedSpaces)> {
    let cursor = snapshot.expanded_cursor;
    let at = utf16_byte_offset(&snapshot.value, cursor)?;
    let (before, after) = snapshot.value.split_at(at);
    let space_before = before
        .chars()
        .next_back()
        .is_some_and(|ch| !t3_contracts::wire::trim_js(ch.encode_utf8(&mut [0; 4])).is_empty());
    let leading = if space_before { " " } else { "" };
    let tail = after.strip_prefix(' ').unwrap_or(after);
    let source = citations::serialize(citation);
    let prompt = format!("{before}{leading}{source} {tail}");
    let start = cursor + usize::from(space_before);
    if !collect_atoms(&prompt).iter().any(|atom| {
        atom.kind == AtomKind::Citation && atom.range.start == start && atom.source == source
    }) {
        return None;
    }
    let end = start + utf16_len(&source) + 1;
    let cursor = collapse_cursor(&prompt, end, false);
    Some((
        CitationEdit {
            prompt,
            cursor,
            restore_focus: false,
        },
        start,
        CitationInsertedSpaces {
            before: space_before,
            after: after == tail,
        },
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CommentAction {
    Save,
    Send,
    Cancel,
    Outside,
}
