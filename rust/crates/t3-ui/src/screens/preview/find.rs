use nsh_core::{element::Composition, keymap::When, prelude::*};
use t3_client::{preview::socket::BrowserInput, types::ThreadKey};

use super::stream::StreamControls;
use crate::{
    i18n::{t, ts},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        icon::Icon,
    },
};

pub(crate) fn active_find() -> Signal<Option<(ThreadKey, FindBar)>> {
    global()
}

#[derive(Clone, Copy)]
pub(crate) struct FindBar {
    controls: StreamControls,
    open: Signal<bool>,
    input: ElementRef,
    query: Signal<String>,
    sequence: Signal<u32>,
    pending: Signal<Option<u32>>,
    result: Signal<Option<Result<bool, ()>>>,
}

impl PartialEq for FindBar {
    fn eq(&self, other: &Self) -> bool {
        self.open == other.open
    }
}

impl FindBar {
    pub(super) fn new(controls: StreamControls) -> Self {
        Self {
            controls,
            open: signal(false),
            input: element_ref(),
            query: signal(String::new()),
            sequence: signal(0),
            pending: signal(None),
            result: signal(None),
        }
    }

    pub(crate) fn open(self) {
        if !untracked(|| self.controls.supports_find()) {
            return;
        }
        if self.open.get_untracked() {
            self.input.focus();
            let length = self
                .query
                .with_untracked(|text| text.encode_utf16().count());
            self.input.set_selection(0, length as u32);
        } else {
            self.open.set(true);
        }
    }

    pub(super) fn close(self) {
        if self.query.with_untracked(|query| !query.is_empty()) {
            self.controls.send(BrowserInput::StopFindInPage);
        }
        self.open.set(false);
        self.query.set(String::new());
        self.pending.set(None);
        self.result.set(None);
    }

    pub(super) fn result(self, request_id: u32, found: Option<bool>) {
        if self.pending.get_untracked() == Some(request_id) {
            self.pending.set(None);
            self.result.set(Some(found.ok_or(())));
        }
    }

    fn change(self, query: &str) {
        let query: String = query
            .chars()
            .scan(0, |count, ch| {
                *count += ch.len_utf16();
                (*count <= 200).then_some(ch)
            })
            .collect();
        self.query.set(query);
        self.result.set(None);
        self.pending.set(None);
        if self.query.with_untracked(String::is_empty) {
            self.controls.send(BrowserInput::StopFindInPage);
        } else {
            self.search(true, true);
        }
    }

    fn search(self, forward: bool, new_session: bool) {
        let query = self.query.get_untracked();
        if query.is_empty() || !untracked(|| self.controls.supports_find()) {
            return;
        }
        let id = self.sequence.get_untracked().wrapping_add(1).max(1);
        self.sequence.set(id);
        if self.controls.try_send(BrowserInput::FindInPage {
            query,
            forward,
            new_session,
            request_id: id,
        }) {
            self.pending.set(Some(id));
        } else {
            self.pending.set(None);
            self.result.set(Some(Err(())));
        }
    }

    pub(super) fn view(self) -> impl IntoElement {
        when(
            move || self.open.get(),
            move || {
                let focused = signal(false);
                let composing = signal(false);
                effect(move || {
                    if focused.get() && !composing.get() {
                        let options = KeyOptions {
                            when: When::Always,
                            ..Default::default()
                        };
                        on_key_with("escape", options, move |_| self.close());
                        on_key_with("shift+enter", options, move |_| self.search(false, false));
                    }
                });
                let cannot_step = move || self.result.get() != Some(Ok(true));
                view()
                .app_class(tw("flex min-h-9 shrink-0 items-center gap-0.5 border-b border-border/60 bg-background px-2"))
                .child(crate::ui::input::editable_input()
                    .element_ref(&self.input).auto_focus(true)
                    .label(ts("Find in page")).placeholder(t("Find in page"))
                    .value(move || self.query.get())
                    .max_length(200)
                    .on_focus(move || focused.set(true))
                    .on_blur(move || focused.set(false))
                    .on_composition_change(move |event: &Composition| composing.set(event.composing))
                    .on_change(move |query: &str| self.change(query))
                    .submit_behavior(SubmitBehavior::Submit)
                    .on_submit(move |_: &str| {
                        if !composing.get_untracked() { self.search(true, false); }
                    })
                    .app_class(tw("h-7 min-w-0 flex-1 rounded-md px-2 text-sm")))
                .child(text(move || match self.result.get() {
                    Some(Ok(false)) => t("No matches"),
                    Some(Err(())) => t("Search unavailable"),
                    _ => String::new(),
                }).app_class(tw("px-1 text-xs text-muted-foreground")))
                .child(button(ButtonContent::Icon { icon: Icon::ChevronUp, label: t("Previous match") },
                    ButtonVariant::Ghost, ButtonSize::IconXs, cannot_step, move || self.search(false, false)))
                .child(button(ButtonContent::Icon { icon: Icon::ChevronDown, label: t("Next match") },
                    ButtonVariant::Ghost, ButtonSize::IconXs, cannot_step, move || self.search(true, false)))
                .child(button(ButtonContent::Icon { icon: Icon::X, label: t("Close find") },
                    ButtonVariant::Ghost, ButtonSize::IconXs, || false, move || self.close()))
            },
        )
    }
}
