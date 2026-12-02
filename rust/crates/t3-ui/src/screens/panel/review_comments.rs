//! DiffPanel's inline review comments and their composer draft references.

use std::rc::Rc;

use nsh_base::{DiffAnnotation, DiffLine, DiffLineRange, DiffSide, DiffView, DiffViewApi};
use nsh_core::prelude::*;
use nsh_core::{TouchEvent, TouchPhase};
use t3_client::{
    types::ThreadKey,
    view_logic::JsTrim,
    workspace::diff_panel::{
        DiffPanelSnapshot, FilePatchStatus,
        comments::{CommentRange, Side},
    },
};

use super::diff::DiffPanelRuntime;
use crate::i18n::{Value, t, tr};
use crate::runtime::Shared;
use crate::theme::tw;
use crate::ui::button::{ButtonContent, ButtonSize, ButtonVariant, button};
use crate::ui::icon::{Icon, icon_with_class};

#[derive(Clone, Debug, PartialEq)]
pub(super) struct CommentDraft {
    range: CommentRange,
    scope: String,
    label: String,
    ends_at_start: bool,
}

impl CommentDraft {
    pub(super) fn file_still_present(&self, snapshot: &DiffPanelSnapshot) -> bool {
        self.scope == snapshot.resolved.collapse_scope
            && (snapshot.comment_view_range(&self.range).is_some()
                || snapshot.file_patches.as_ref().is_some_and(|patches| {
                    snapshot.shown_files.iter().any(|(key, path)| {
                        key == &self.range.file_key
                            && matches!(
                                patches.status(path),
                                Some(FilePatchStatus::Waiting | FilePatchStatus::Loading)
                            )
                    })
                }))
    }

    pub(super) fn selection(&self, snapshot: Option<&DiffPanelSnapshot>) -> Option<DiffLineRange> {
        let snapshot = snapshot.filter(|s| self.scope == s.resolved.collapse_scope)?;
        let (start, end) = snapshot.comment_view_range(&self.range)?;
        let mut selection = DiffLineRange::default();
        selection.side = diff_side(self.range.side);
        selection.start = u32::try_from(start).ok()?;
        selection.end = u32::try_from(end).ok()?;
        Some(selection)
    }

    fn line(&self, snapshot: &DiffPanelSnapshot) -> Option<u32> {
        let selection = self.selection(Some(snapshot))?;
        Some(if self.ends_at_start {
            selection.start
        } else {
            selection.end
        })
    }
}

/// The native range is normalised. Remember its first line while the pointer moves so the
/// annotation can sit at the head, and reject an opposite-side extension reported as a point.
#[derive(Clone, Default, PartialEq)]
pub(super) struct LineGesture {
    selection: Option<DiffLineRange>,
    anchor: Option<(DiffSide, u32)>,
    pointer: Option<(u32, Points)>,
    pointer_selected: bool,
    dragged: bool,
    blocked: bool,
}

impl LineGesture {
    pub(super) fn touch(&mut self, event: &TouchEvent) {
        let Some(point) = event.points.iter().find(|point| point.changed) else {
            return;
        };
        match event.phase {
            TouchPhase::Start => {
                self.pointer = Some((point.id, point.page.y));
                self.pointer_selected = false;
                self.dragged = false;
            }
            TouchPhase::End | TouchPhase::Cancel => {
                let Some((_, origin)) = self.pointer.filter(|(id, _)| *id == point.id) else {
                    return;
                };
                self.pointer = None;
                self.dragged = (point.page.y - origin).0.abs() > 8.0;
                // NSH ignores rows without a line on the anchor's side. If a drag could
                // not extend past that point, leave it without an annotation control.
                if self.dragged && self.selection.is_some_and(|r| r.start == r.end) {
                    self.blocked = true;
                }
            }
            TouchPhase::Move => {}
        }
    }

    pub(super) fn selection_changed(&mut self, selection: Option<DiffLineRange>) {
        let Some(range) = selection else {
            *self = Self::default();
            return;
        };
        let opposite = self.selection.is_some_and(|prior| prior.side != range.side);
        if range.start == range.end && !self.pointer_selected {
            self.anchor = Some((range.side, range.start));
            self.blocked = opposite;
        } else if !opposite {
            self.blocked = false;
        }
        self.pointer_selected |= self.pointer.is_some();
        self.selection = selection;
    }

    pub(super) fn line_pressed(&mut self, line: DiffLine) {
        if !self.dragged {
            self.anchor = Some((line.side, line.line));
            self.blocked = false;
        }
    }

    fn ends_at_start(&self, range: DiffLineRange) -> bool {
        range.start != range.end && self.anchor == Some((range.side, range.end))
    }
}

/// State belongs to the panel because DiffView recycles its rows.
#[derive(Clone, Copy)]
pub(super) struct ReviewComments {
    pub(super) draft: Signal<Option<CommentDraft>>,
    text: Signal<String>,
    error: Signal<Option<String>>,
}

impl ReviewComments {
    pub(super) fn new() -> Self {
        Self {
            draft: signal(None),
            text: signal(String::new()),
            error: signal(None),
        }
    }

    fn open(self, draft: CommentDraft) {
        self.text.set(String::new());
        self.error.set(None);
        self.draft.set(Some(draft));
    }

    pub(super) fn clear(self, diff: ComponentRef<DiffView>) {
        self.draft.set(None);
        self.text.set(String::new());
        self.error.set(None);
        if let Some(api) = diff.api::<DiffViewApi>() {
            api.set_selected_lines(None);
        }
    }
}

fn side_of(side: DiffSide) -> Side {
    match side {
        DiffSide::Old => Side::Old,
        DiffSide::New => Side::New,
    }
}

fn diff_side(side: Side) -> DiffSide {
    match side {
        Side::Old => DiffSide::Old,
        Side::New => DiffSide::New,
    }
}

fn view_annotation(id: &str, side: Side, line: u32) -> DiffAnnotation {
    let mut annotation = DiffAnnotation::default();
    annotation.id = SharedString::from(id.to_owned());
    annotation.side = diff_side(side);
    annotation.line = line;
    annotation
}

pub(super) fn view_annotations(
    snapshot: Option<&DiffPanelSnapshot>,
    draft: Option<&CommentDraft>,
) -> Vec<DiffAnnotation> {
    let Some(snapshot) = snapshot else {
        return Vec::new();
    };
    let mut annotations: Vec<_> = snapshot
        .annotations
        .iter()
        .filter_map(|saved| {
            Some(view_annotation(
                &saved.id,
                saved.side,
                u32::try_from(saved.line).ok()?,
            ))
        })
        .collect();
    if let Some(draft) = draft.filter(|draft| draft.file_still_present(snapshot))
        && let Some(line) = draft.line(snapshot)
    {
        annotations.push(view_annotation("draft", draft.range.side, line));
    }
    annotations
}

pub(super) fn add_comment_control(
    runtime: DiffPanelRuntime,
    snapshot: Signal<Option<Shared<DiffPanelSnapshot>>>,
    comments: ReviewComments,
    gesture: Signal<LineGesture>,
    range: DiffLineRange,
) -> impl IntoElement {
    let side = side_of(range.side);
    let lines = (range.start as usize, range.end as usize);
    let anchor = computed(move || {
        if comments.draft.with(Option::is_some) || gesture.with(|gesture| gesture.blocked) {
            return None;
        }
        snapshot.with(|snapshot| snapshot.as_ref()?.capture_comment_range(side, lines))
    });
    dynamic(move || {
        let anchor = anchor.get()?;
        let runtime = runtime.clone();
        Some(button(
            ButtonContent::Icon {
                icon: Icon::Plus,
                label: t("Add comment"),
            },
            ButtonVariant::Default,
            ButtonSize::IconXs,
            || false,
            move || {
                let Some(s) = snapshot.get_untracked() else {
                    return;
                };
                if gesture.with_untracked(|state| state.blocked)
                    || s.capture_comment_range(side, lines).as_ref() != Some(&anchor)
                {
                    return;
                }
                if let Some(label) = runtime.0.draft_comment_label(&s.0, side, lines) {
                    comments.open(CommentDraft {
                        range: anchor.clone(),
                        scope: s.resolved.collapse_scope.clone(),
                        label,
                        ends_at_start: gesture
                            .with_untracked(|gesture| gesture.ends_at_start(range)),
                    });
                }
            },
        ))
    })
}

pub(super) fn comment_annotation(
    runtime: DiffPanelRuntime,
    key: ThreadKey,
    snapshot: Signal<Option<Shared<DiffPanelSnapshot>>>,
    comments: ReviewComments,
    diff: ComponentRef<DiffView>,
    annotation: DiffAnnotation,
) -> AnyElement {
    let id = annotation.id.to_string();
    if id == "draft" {
        let Some(draft) = comments.draft.get_untracked() else {
            return view().into_element();
        };
        let label = draft.label.clone();
        let submit = move || {
            let text = comments
                .text
                .with_untracked(|text| text.js_trim().to_owned());
            if text.is_empty() {
                return;
            }
            let Some(s) = snapshot
                .get_untracked()
                .filter(|s| draft.file_still_present(&s.0))
            else {
                return;
            };
            let Some(mut lines) = s.comment_view_range(&draft.range) else {
                return;
            };
            if draft.ends_at_start {
                lines = (lines.1, lines.0);
            }
            match runtime
                .0
                .add_review_comment(&key, &s.0, draft.range.side, lines, &text)
            {
                Ok(()) => comments.clear(diff),
                Err(error) => comments.error.set(Some(error.to_string())),
            }
        };
        return view()
            .app_class(tw("py-1"))
            .child(diff_comment_draft(
                label,
                comments,
                move || comments.clear(diff),
                submit,
            ))
            .into_element();
    }
    let saved = computed(move || {
        snapshot.with(|s| {
            let s = s.as_ref()?;
            s.annotations.iter().find(|a| a.id == id).cloned()
        })
    });
    view()
        .app_class(tw("border-y border-border/30"))
        .child(dynamic(move || {
            let saved = saved.get()?;
            let runtime = runtime.clone();
            let key = key.clone();
            Some(diff_comment(saved.text, move || {
                if let Some(api) = diff.api::<DiffViewApi>() {
                    api.set_selected_lines(None);
                }
                if let Err(error) = runtime.0.remove_review_comment(&key, &saved.id) {
                    comments.error.set(Some(error.to_string()));
                }
            }))
        }))
        .into_element()
}

fn diff_comment(text_value: String, on_delete: impl Fn() + 'static) -> impl IntoElement {
    view()
        .app_class(tw(
            "flex flex-row min-w-0 items-start gap-2.5 border-s-2 border-primary/55 bg-primary/[0.045] px-3 py-2.5 font-sans text-foreground",
        ))
        .child(icon_with_class(
            Icon::MessageCircle,
            "size-3.5 h-5 shrink-0 text-primary/70",
        ))
        .child(
            text(text_value)
                .select_text()
                .app_class(tw("min-w-0 flex-1 text-sm leading-5")),
        )
        .child(
            view().app_class(tw("-my-1 -mr-1 flex flex-row shrink-0"))
                .child(button(
                    ButtonContent::Icon { label: t("Delete comment"), icon: Icon::Trash2 },
                    ButtonVariant::GhostMuted,
                    ButtonSize::IconXs,
                    || false,
                    on_delete,
                )),
        )
}

fn diff_comment_draft(
    range_label: String,
    comments: ReviewComments,
    on_cancel: impl Fn() + 'static,
    on_comment: impl Fn() + 'static,
) -> impl IntoElement {
    let on_cancel: Rc<dyn Fn()> = Rc::new(on_cancel);
    let on_comment: Rc<dyn Fn()> = Rc::new(on_comment);
    let cancel_key = on_cancel.clone();
    let comment_key = on_comment.clone();
    let input = element_ref();
    after_answer(move || {
        input.focus();
        let end = comments
            .text
            .with_untracked(|text| text.encode_utf16().count() as u32);
        input.set_selection(end, end);
    });
    let focused = signal(false);
    effect(move || {
        if !focused.get() {
            return;
        }
        let options = KeyOptions {
            when: nsh_core::keymap::When::Always,
            for_focus: true,
            ..Default::default()
        };
        let cancel = cancel_key.clone();
        on_key_with("escape", options, move |_| cancel());
        for key in ["ctrl+enter", "meta+enter"] {
            let comment = comment_key.clone();
            on_key_with(key, options, move |_| comment());
        }
    });
    view()
        .app_class(tw("px-3 py-2 font-sans text-foreground"))
        .child(
            crate::ui::input::editable_input()
                .element_ref(&input)
                .test_id("review-comment-editor")
                .label(tr(
                    "Comment on lines {range}",
                    &[("range", Value::Text(range_label))],
                ))
                .multiline(true)
                .on_focus(move || focused.set(true))
                .on_blur(move || focused.set(false))
                .value(move || comments.text.get())
                .on_change(move |value: &str| comments.text.set(value.to_owned()))
                .placeholder(t("Add a comment…"))
                .app_class(tw(
                    "min-h-16 w-full rounded-md border border-input bg-background px-3 py-2 text-sm text-foreground",
                )),
        )
        .child(dynamic(move || {
            comments
                .error
                .get()
                .map(|error| text(error).app_class(tw("mt-1 text-2xs text-error/80")))
        }))
        .child(
            view()
                .app_class(tw("mt-1.5 flex flex-row flex-wrap items-center gap-1"))
                .child(text(t("⌘/Ctrl Enter to send")).app_class(tw("mr-auto text-3xs text-muted-foreground/70")))
                .child(button(
                    ButtonContent::Label(t("Cancel")),
                    ButtonVariant::GhostMuted,
                    ButtonSize::Xs,
                    || false,
                    move || on_cancel(),
                ))
                .child(button(
                    ButtonContent::Label(t("Comment")),
                    ButtonVariant::Default,
                    ButtonSize::Xs,
                    move || comments.text.with(|text| text.js_trim().is_empty()),
                    move || on_comment(),
                )),
        )
}
