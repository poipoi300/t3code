//! The composer owns the edit even if its inline chip is remounted.
use std::{cell::RefCell, rc::Rc};

use futures::StreamExt;
use nsh_core::prelude::*;
use t3_client::{
    operations::ComposerDispatchMode,
    platform::Platform,
    thread_views::{
        composer::{
            citation_comments::{
                CitationEdit, CitationInsertedSpaces, ComposerCitationCommentContext,
                OpenCitationComment,
            },
            citations,
            draft_service::{ComposerDraftService, ComposerDraftView},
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

type CitationTrigger = dyn Fn(usize, &str, ElementRef);
type ResumeComposer = dyn Fn(usize, &str);

#[derive(Clone)]
pub(in crate::screens) struct EditCitation {
    pub toggle: Rc<CitationTrigger>,
    pub attach_trigger: Rc<CitationTrigger>,
    pub resume: Rc<ResumeComposer>,
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub comment: Rc<ProbeComment>,
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub pencil: Option<Stored<Option<ElementRef>>>,
}
type Submit = Rc<dyn Fn(ComposerSnapshot, ComposerDispatchMode) -> bool>;

#[cfg(all(test, not(target_arch = "wasm32")))]
type ProbeComment = dyn Fn(Option<String>) -> Option<String>;

#[cfg(all(test, not(target_arch = "wasm32")))]
type ProbeSave = Rc<dyn Fn()>;

// Exercise Save before rewrite effects and give the mounted pencil keyboard focus.
#[cfg(all(test, not(target_arch = "wasm32")))]
#[derive(Clone, Copy)]
pub(super) struct CitationEditorProbe {
    pub save: Stored<Option<ProbeSave>>,
    pub pencil: Stored<Option<ElementRef>>,
}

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
    let opened_prompt = Rc::new(RefCell::new(None::<Rc<ComposerDraftView>>));
    let trigger = signal(None::<ElementRef>);
    let focus = element_ref();
    let fallback_anchor = element_ref();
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
        let opened_prompt = opened_prompt.clone();
        Rc::new(
            move |start: usize, inserted: Option<CitationInsertedSpaces>, anchor| {
                let view = service.view(&key);
                let token = start.to_string();
                if comments.open(token, start, None, inserted).is_err() {
                    return false;
                }
                opened_prompt.replace(Some(view.clone()));
                trigger.set(anchor);
                let _ = editor.sync(&view.prompt, view.cursor);
                true
            },
        )
    };
    if let Some(citations) = ThreadCitations::for_thread(&key) {
        let editor = editor.clone();
        let service = service.clone();
        let key = key.clone();
        let open = open.clone();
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
            open(start, Some(spaces), None)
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
        let opened_prompt = opened_prompt.clone();
        move || {
            let view = service.view(&key);
            opened_prompt.borrow().as_ref().is_some_and(|opened| {
                view.draft_key == opened.draft_key && view.prompt == opened.prompt
            })
        }
    };
    let check = Rc::new(check);
    let settle_rewrite = {
        let comments = comments.clone();
        let service = service.clone();
        let opened_prompt = opened_prompt.clone();
        move |save: bool| {
            let Some(open) = comments.snapshot() else {
                return;
            };
            if let Some(opened) = opened_prompt.borrow_mut().take()
                && save
                && service.view_key(&opened.draft_key).prompt == opened.prompt
                && let Ok(Some(edit)) = comments.before_controlled_rewrite(&opened.prompt)
            {
                let _ = service.set_prompt_key(&opened.draft_key, edit.prompt, edit.cursor);
            }
            let _ = comments.dismiss(&open.key, "escape-key");
        }
    };
    cleanup({
        let settle = settle_rewrite.clone();
        move || settle(true)
    });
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
        let settle = settle_rewrite.clone();
        let opened_prompt = opened_prompt.clone();
        let service = service.clone();
        let key = key.clone();
        Rc::new(move |action: CommentAction| {
            let Some(open) = comments.snapshot() else {
                return;
            };
            if !check() {
                let switched = opened_prompt
                    .borrow()
                    .as_ref()
                    .is_some_and(|opened| service.editor_draft_key(&key) != opened.draft_key);
                settle(switched);
                return;
            }
            match action {
                CommentAction::Save | CommentAction::Send => {
                    let comment = draft.get_untracked();
                    if let Ok(edit) = comments.save(&open.key, &comment) {
                        let send = action == CommentAction::Send;
                        let cursor = edit.cursor;
                        apply(edit, !send);
                        if send && !submit(editor.read_snapshot(), ComposerDispatchMode::Auto) {
                            let _ = editor.focus_at(cursor);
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
    #[cfg(all(test, not(target_arch = "wasm32")))]
    if let Some(CitationEditorProbe { save: probe, .. }) = use_context() {
        let save = finish.clone();
        probe.replace(Some(Rc::new(move || save(CommentAction::Save))));
        cleanup(move || {
            probe.try_with(Option::take);
        });
    }
    {
        let check = check.clone();
        let opened_prompt = opened_prompt.clone();
        let comments = comments.clone();
        effect(move || {
            let current = drafts.view.get();
            if comments.snapshot().is_some() && !check() {
                let switched = opened_prompt
                    .borrow()
                    .as_ref()
                    .is_some_and(|opened| current.draft_key != opened.draft_key);
                settle_rewrite(switched);
            }
        });
    }
    let toggle = {
        let editor = editor.clone();
        let comments = comments.clone();
        let finish = finish.clone();
        let service = service.clone();
        let key = key.clone();
        move |pos, source: &str, anchor| {
            if !allowed.get_untracked() {
                return;
            }
            let map = editor.read_map();
            let Some(run) = citation_run(&map, pos, source) else {
                return;
            };
            if comments
                .snapshot()
                .is_some_and(|open| is_open_citation(&open, run.md_start, source))
            {
                finish(CommentAction::Outside);
                return;
            }
            if comments.snapshot().is_some() {
                finish(CommentAction::Outside);
                if comments.snapshot().is_some() {
                    return;
                }
            }
            // The previous comment can change offsets. Read the clicked atom again before opening.
            let map = editor.read_map();
            if let Some(run) = citation_run(&map, pos, source) {
                let snapshot = editor.read_snapshot();
                if service
                    .set_prompt(&key, snapshot.value, snapshot.cursor)
                    .is_ok()
                {
                    open(run.md_start, None, Some(anchor));
                }
            }
        }
    };
    let resume = {
        let editor = editor.clone();
        move |pos, source: &str| {
            let map = editor.read_map();
            if let Some(run) = citation_run(&map, pos, source) {
                let _ = editor.select_markdown_offset(run.md_start + run.md_len);
                editor.focus();
            }
        }
    };
    let attach_trigger = {
        let comments = comments.clone();
        let editor = editor.clone();
        move |pos, source: &str, anchor: ElementRef| {
            let Some(open) = comments.snapshot() else {
                return;
            };
            let map = editor.read_map();
            if citation_run(&map, pos, source)
                .is_some_and(|run| is_open_citation(&open, run.md_start, source))
                && trigger.get_untracked().and_then(|trigger| trigger.node()) != anchor.node()
            {
                trigger.set(Some(anchor));
            }
        }
    };
    provide_context(EditCitation {
        toggle: Rc::new(toggle),
        attach_trigger: Rc::new(attach_trigger),
        resume: Rc::new(resume),
        #[cfg(all(test, not(target_arch = "wasm32")))]
        comment: {
            let comments = comments.clone();
            Rc::new(move |draft| {
                let open = comments.snapshot()?;
                if let Some(draft) = draft {
                    comments
                        .draft_changed(&open.key, draft)
                        .expect("the open citation accepts a draft");
                }
                Some(open.citation.text.clone())
            })
        },
        #[cfg(all(test, not(target_arch = "wasm32")))]
        pencil: use_context::<CitationEditorProbe>().map(|probe| probe.pencil),
    });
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
    view()
        .child(view().element_ref(&fallback_anchor).w_full().h(px(0.0)))
        .child(dynamic(move || {
        let token = active.get()?;
        let trigger = trigger.get();
        // Draft text and validation are reactive props so typing keeps the same native field.
        Some(untracked(|| {
            let finish_outside = finish.clone();
            let finish_escape = finish.clone();
            let cancel = finish.clone();
            let save = finish.clone();
            let field = comments.clone();
            let popup = overlay();
            // The zero-height sibling owns outside-press handling. The editor
            // supplies only the vertical edges used to place the popup.
            let popup = match trigger {
                Some(trigger) => popup.anchor_content(&trigger),
                None => popup.anchor_beside(&fallback_anchor, &anchor),
            };
            popup.placement(Placement::Top)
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
    })).into_element()
}

fn is_open_citation(open: &OpenCitationComment, start: usize, source: &str) -> bool {
    (open.start, open.source.as_str()) == (start, source)
}

fn citation_run<'a>(
    map: &'a t3_client::thread_views::composer::editor::RichDocMap,
    pos: usize,
    source: &str,
) -> Option<&'a t3_client::thread_views::composer::editor::RichRun> {
    map.runs.iter().find(|run| {
        run.pm_pos == pos
            && run.node_name.as_deref() == Some("composer-citation")
            && citation_source(&map.value, run.md_start, source).is_some()
    })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn citation_pencil_matches_atom_source_and_position() {
        let citation = serde_json::from_value(serde_json::json!({
            "version": 1, "environmentId": "env", "threadId": "thread",
            "messageId": "message", "text": "word", "start": 0, "end": 4, "prefix": "", "suffix": ""
        }))
        .unwrap();
        let open = OpenCitationComment {
            key: "key".into(),
            source_anchor: None,
            start: 12,
            source: citations::serialize(&citation),
            citation,
            remove_on_cancel: None,
            draft: None,
        };
        assert!(is_open_citation(&open, 12, &open.source));
        // A controlled rewrite can put a different atom at the same position.
        assert!(!is_open_citation(&open, 12, "replacement atom"));
        // The same citation can occur twice in one draft.
        assert!(!is_open_citation(&open, 40, &open.source));
    }
}
