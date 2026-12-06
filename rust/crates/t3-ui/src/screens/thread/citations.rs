//! A selection belongs to one mounted assistant cell. Its citation uses the rendered
//! message's coordinates, which survive virtualization and can be shared with the web.
use std::{ops::Range, rc::Rc, time::Duration};

use nsh_base::text_view::TextViewSource;
use nsh_core::prelude::*;
use t3_client::{
    thread_views::{
        composer::reply::{create_assistant_text_selector, resolve_assistant_text},
        document::utf16_len,
    },
    types::ThreadKey,
};
use t3_contracts::{
    assistant_citations::{ASSISTANT_CITATION_MAX_TEXT_LENGTH, AssistantCitation},
    base_schemas::MessageId,
};

use super::blocks::flatten::BlockId;
use crate::{
    i18n::{Text, t},
    screens::composer::chips::CitationAction,
    state::nav::{Navigator, Route},
    theme::tw,
    ui::{
        icon::{Icon, icon_with_class},
        toast::{ToastOptions, Variant, toast_manager},
    },
};

pub(super) type InsertCitation = Rc<dyn Fn(&AssistantCitation) -> bool>;

#[derive(Clone)]
pub(super) struct ThreadCitations {
    key: ThreadKey,
    pub request: Signal<Option<Rc<AssistantCitation>>>,
    pub insert: Stored<Option<InsertCitation>>,
    pub mark: Signal<Option<Rc<CitationMark>>>,
    warned: Stored<Option<Rc<AssistantCitation>>>,
}

// Cross-thread activation is consumed by the foreground destination workspace.
#[derive(Clone, Default)]
struct PendingCitation(Option<Rc<AssistantCitation>>);

pub(super) fn source_thread(citation: &AssistantCitation) -> ThreadKey {
    ThreadKey {
        environment: citation.environment_id.clone(),
        thread: citation.thread_id.clone(),
    }
}

impl ThreadCitations {
    pub fn new(key: ThreadKey) -> Self {
        let pending = global::<PendingCitation>();
        let request = signal_with(None, SignalEquals::Never);
        if let Some(nav) = use_context::<Navigator>() {
            let local = key.clone();
            effect(move || {
                let Some(citation) = pending.get().0 else {
                    return;
                };
                let target = source_thread(&citation);
                if nav.top() != Route::Thread(target.clone()) {
                    pending.set(PendingCitation::default());
                } else if target == local {
                    pending.set(PendingCitation::default());
                    request.set(Some(citation));
                }
            });
        }
        Self {
            key,
            request,
            insert: stored(None),
            mark: signal(None),
            warned: stored(None),
        }
    }

    pub fn feedback(&self) -> CitationFeedback {
        CitationFeedback {
            request: self.request,
            warned: self.warned,
        }
    }

    pub fn for_thread(key: &ThreadKey) -> Option<Self> {
        use_context::<Self>().filter(|state| &state.key == key)
    }

    pub fn open_action(&self) -> CitationAction {
        let pending = global::<PendingCitation>();
        let nav = use_context::<Navigator>();
        let runtime = use_context::<crate::runtime::Rt>();
        let this = self.clone();
        Rc::new(move |citation| {
            let target = source_thread(citation);
            if target == this.key {
                this.request.set(Some(Rc::new(citation.clone())));
            } else if let Some(nav) = nav
                && (target.environment == this.key.environment
                    || runtime.is_some_and(|runtime| {
                        runtime
                            .environments()
                            .iter()
                            .any(|environment| environment.id == target.environment)
                    }))
            {
                nav.open(Route::Thread(target));
                pending.set(PendingCitation(Some(Rc::new(citation.clone()))));
            } else {
                unavailable();
            }
        })
    }
}

pub(super) fn provide_thread_citations(key: ThreadKey) {
    provide_context(ThreadCitations::new(key));
}

pub(super) fn notice(title: &'static str, description: &'static str) {
    toast_manager().add(ToastOptions {
        variant: Variant::Warning,
        title: Text::from(title),
        description: Some(Text::from(description)),
        timeout: Some(Duration::from_secs(6)),
        ..Default::default()
    });
}

pub(super) fn unavailable() {
    notice(
        "The cited response is unavailable",
        "It may have been removed. The selected text is still saved in your citation.",
    );
}

#[derive(Clone, Copy)]
pub(super) struct CitationFeedback {
    request: Signal<Option<Rc<AssistantCitation>>>,
    warned: Stored<Option<Rc<AssistantCitation>>>,
}

impl CitationFeedback {
    pub fn changed(self, request: &Rc<AssistantCitation>) {
        if !self.request.with_untracked(|active| {
            active
                .as_ref()
                .is_some_and(|active| Rc::ptr_eq(active, request))
        }) || self.warned.with(|warned| {
            warned
                .as_ref()
                .is_some_and(|warned| Rc::ptr_eq(warned, request))
        }) {
            return;
        }
        self.warned.replace(Some(request.clone()));
        notice(
            "The quoted text has changed",
            "Showing the source response. The saved quote is unchanged.",
        );
    }
}

#[derive(Debug, Clone)]
pub(super) struct CitationMark {
    pub block: BlockId,
    pub request: Rc<AssistantCitation>,
    // Validate again against the cell's current text before rendering a retained mark.
    pub rendered: String,
    pub range: Range<usize>,
}

impl PartialEq for CitationMark {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.request, &other.request)
            && self.block == other.block
            && self.rendered == other.rendered
            && self.range == other.range
    }
}

pub(super) struct CitationTarget {
    pub block: BlockId,
    pub mark: Option<CitationMark>,
}

struct CitationBlock {
    id: BlockId,
    range: Range<usize>,
    mounts_citation: bool,
}

#[derive(Default)]
pub(super) struct CitationDocument {
    text: String,
    blocks: Vec<CitationBlock>,
}

impl CitationDocument {
    pub fn add(&mut self, block: BlockId, rendered: &str, mounts_citation: bool) {
        if rendered.is_empty() {
            return;
        }
        if !self.text.is_empty() {
            self.text.push('\n');
        }
        let start = self.text.len();
        self.text.push_str(rendered);
        self.blocks.push(CitationBlock {
            id: block,
            range: start..self.text.len(),
            mounts_citation,
        });
    }

    pub fn capture(
        &self,
        key: &ThreadKey,
        message_id: MessageId,
        block: &BlockId,
        source: &TextViewSource,
        selection: &TextSelectionEvent,
    ) -> Option<AssistantCitation> {
        let range = &self.blocks.iter().find(|cell| &cell.id == block)?.range;
        let rendered = &self.text[range.clone()];
        if source.plain_text() != rendered {
            return None;
        }
        let slice = source.selection_range(selection)?;
        let offset = utf16_len(&self.text[..range.start]);
        let from = offset + utf16_len(&rendered[..slice.start]);
        let to = from + utf16_len(&rendered[slice]);
        let selector = create_assistant_text_selector(&self.text, from, to)?;
        Some(AssistantCitation {
            version: 1,
            environment_id: key.environment.clone(),
            thread_id: key.thread.clone(),
            message_id,
            text: selector.text,
            comment: None,
            start: selector.start as u64,
            end: selector.end as u64,
            prefix: selector.prefix,
            suffix: selector.suffix,
        })
    }

    pub fn resolve(&self, citation: &Rc<AssistantCitation>) -> Option<CitationTarget> {
        let range = selected_whitespace(
            &self.text,
            resolve_assistant_text(&self.text, citation)?,
            &citation.text,
        );
        let cell = self
            .blocks
            .iter()
            .find(|cell| cell.range.start <= range.start && range.end <= cell.range.end)?;
        let mark = cell.mounts_citation.then(|| CitationMark {
            block: cell.id.clone(),
            request: citation.clone(),
            rendered: self.text[cell.range.clone()].into(),
            range: range.start - cell.range.start..range.end - cell.range.start,
        });
        Some(CitationTarget {
            block: cell.id.clone(),
            mark,
        })
    }
}

/// `range`, the quote's place in `text` as `resolve_assistant_text` finds it, with the whitespace at
/// its two ends cut down to what the quote itself holds.
///
/// The quote is matched with every run of whitespace collapsed to one space, so a quote that begins
/// or ends in whitespace matches the whole run in `text`: a selection that ends with a no-break
/// space at the end of a cell takes in the line feed after it and the next cell's start, which no
/// single cell holds, and one that begins at the last of three spaces paints all three. A selection
/// that ends in whitespace holds the first of the run's characters (what follows is the next
/// character the quote has), and one that begins with whitespace holds the last of them.
fn selected_whitespace(text: &str, range: Range<usize>, quote: &str) -> Range<usize> {
    // What `\s` and `trim` mean in JavaScript, as `resolve_assistant_text` collapses.
    let is_js_whitespace =
        |ch: char| t3_contracts::wire::trim_js(ch.encode_utf8(&mut [0; 4])).is_empty();
    let count = |chars: &mut dyn Iterator<Item = char>| {
        chars.take_while(|ch| is_js_whitespace(*ch)).count()
    };
    let leading = count(&mut quote.chars());
    let trailing = count(&mut quote.chars().rev());
    let found = &text[range.clone()];
    let mut start = range.start;
    let run = found.len() - found.trim_start_matches(is_js_whitespace).len();
    if leading > 0 && run > 0 {
        // The last `leading` characters of the run.
        let kept = found[..run]
            .char_indices()
            .rev()
            .nth(leading - 1)
            .map_or(0, |(at, _)| at);
        start += kept;
    }
    let mut end = range.end;
    let run = found.len() - found.trim_end_matches(is_js_whitespace).len();
    if trailing > 0 && run > 0 {
        // The first `trailing` characters of the run.
        let run_start = found.len() - run;
        let kept = found[run_start..]
            .char_indices()
            .nth(trailing)
            .map_or(run, |(at, _)| at);
        end = range.start + run_start + kept;
    }
    if start < end { start..end } else { range }
}

pub(super) fn selection_toolbar(
    child: AnyElement,
    citations: ThreadCitations,
    capture: impl Fn(&TextSelectionEvent) -> Option<AssistantCitation> + 'static,
) -> AnyElement {
    let capture = Rc::new(capture);
    let selected = signal(None::<(TextSelectionEvent, AssistantCitation)>);
    let cell = element_ref();
    let cite_button = element_ref();
    let click_capture = capture.clone();
    let focused = signal(false);
    let nav = use_context::<Navigator>();
    let key = citations.key.clone();
    let palette = crate::screens::palette::palette_controller();
    effect(move || {
        let foreground = nav.is_none_or(|nav| nav.top() == Route::Thread(key.clone()));
        if foreground
            && !palette.is_open()
            && !focused.get()
            && selected.with(|selected| {
                selected.as_ref().is_some_and(|(event, _)| {
                    utf16_len(&event.text) <= ASSISTANT_CITATION_MAX_TEXT_LENGTH
                })
            })
        {
            on_key_with(
                "tab",
                KeyOptions {
                    when: nsh_core::keymap::When::Always,
                    for_focus: true,
                    ..Default::default()
                },
                move |_| {
                    focused.set(true);
                    cite_button.focus();
                },
            );
        }
    });
    cite_button.on_focus_in(move || focused.set(true));
    cite_button.on_focus_out(move || focused.set(false));
    view()
        .element_ref(&cell)
        .test_id("assistant-citation-source")
        .selectable(true)
        .on_text_selection_change(move |event: &TextSelectionEvent| {
            if event.text.is_empty() && focused.get_untracked() {
                return;
            }
            selected.set(capture(event).map(|citation| (event.clone(), citation)));
        })
        .child(child)
        .child(dynamic(move || {
            let (selection, citation) = selected.get()?;
            let bounds = selection.page_bounds;
            let too_long = utf16_len(&selection.text) > ASSISTANT_CITATION_MAX_TEXT_LENGTH;
            let capture = click_capture.clone();
            let insert = citations.insert;
            Some(untracked(|| {
                let popup = overlay();
                let popup = match bounds {
                    Some(bounds) => popup.anchor_bounds(move || bounds),
                    None => popup.anchor_content(&cell),
                };
                popup.placement(Placement::Top)
                    .align(Align::End)
                    .offset(px(8.0))
                    .margin(px(8.0))
                    .on_cancel(move || selected.set(None))
                    .on_press_outside(move |_: &Point<Points>| selected.set(None))
                    .child(nsh_base::button()
                        .element_ref(&cite_button)
                        .test_id("assistant-selection-cite")
                        .app_class(tw("z-40 flex items-center gap-1.5 rounded-md border bg-popover px-2 py-1 text-xs text-popover-foreground shadow-md"))
                        .accessibility_label(t(if too_long {
                            "Selection is too long to cite"
                        } else {
                            "Cite selection in composer"
                        }))
                        .disabled(too_long)
                        .on_press(move || {
                            if capture(&selection).as_ref() != Some(&citation) {
                                selected.set(None);
                                return;
                            }
                            let insert = insert.get();
                            if insert.is_some_and(|insert| insert(&citation)) {
                                selected.set(None);
                            } else {
                                notice("The composer is not ready", "Try citing the selection after the connection or pending input is resolved.");
                            }
                        })
                        .child(icon_with_class(Icon::Quote, "size-3.5"))
                        .child(text(t(if too_long { "Shorten selection" } else { "Cite" }))))
            }))
        }))
        .into_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(target_arch = "wasm32"))]
    use nsh_engine::{EngineConfig, Root};
    #[cfg(not(target_arch = "wasm32"))]
    use nsh_testing::Headless;
    use t3_client::types::{EnvironmentId, ThreadId};

    #[cfg(not(target_arch = "wasm32"))]
    #[component]
    fn CitationPendingFixture() -> impl IntoElement {
        let origin = ThreadKey {
            environment: EnvironmentId("env".into()),
            thread: ThreadId("origin".into()),
        };
        let target = ThreadKey {
            thread: ThreadId("target".into()),
            ..origin.clone()
        };
        let nav = Navigator::new(Route::Thread(origin.clone()));
        provide_context(nav);
        let origin = ThreadCitations::new(origin);
        let jump = origin.open_action();
        let request = AssistantCitation {
            version: 1,
            environment_id: target.environment.clone(),
            thread_id: target.thread.clone(),
            message_id: MessageId("message".into()),
            text: "quoted text".into(),
            start: 0,
            end: 11,
            prefix: String::new(),
            suffix: String::new(),
            comment: None,
        };
        let return_target = target.clone();
        let mounted = signal(false);
        view()
            .child(
                nsh_base::button()
                    .test_id("queue-jump")
                    .on_press(move || jump(&request))
                    .child(text("Queue jump")),
            )
            .child(
                nsh_base::button()
                    .test_id("leave-target")
                    .on_press(move || nav.open(Route::Home))
                    .child(text("Leave target")),
            )
            .child(
                nsh_base::button()
                    .test_id("return-target")
                    .on_press(move || {
                        nav.open(Route::Thread(return_target.clone()));
                        mounted.set(true);
                    })
                    .child(text("Return target")),
            )
            .child(dynamic(move || {
                mounted.get().then(|| {
                    let destination = ThreadCitations::new(target.clone());
                    text(move || {
                        if destination.request.get().is_some() {
                            "Stale request"
                        } else {
                            "No request"
                        }
                    })
                })
            }))
    }

    fn cells(texts: &[&str]) -> CitationDocument {
        let mut document = CitationDocument::default();
        for (index, text) in texts.iter().enumerate() {
            document.add(
                BlockId {
                    message_id: "message".into(),
                    index,
                },
                text,
                true,
            );
        }
        document
    }

    /// The citation of `document.text[bytes]`, as `capture` saves it.
    fn citation(document: &CitationDocument, bytes: Range<usize>) -> Rc<AssistantCitation> {
        let from = utf16_len(&document.text[..bytes.start]);
        let to = from + utf16_len(&document.text[bytes]);
        let selector = create_assistant_text_selector(&document.text, from, to).unwrap();
        Rc::new(AssistantCitation {
            version: 1,
            environment_id: EnvironmentId("env".into()),
            thread_id: ThreadId("thread".into()),
            message_id: MessageId("message".into()),
            text: selector.text,
            comment: None,
            start: selector.start as u64,
            end: selector.end as u64,
            prefix: selector.prefix,
            suffix: selector.suffix,
        })
    }

    /// The cell and the part of it that `bytes` of the message's text is painted as.
    fn painted(document: &CitationDocument, bytes: Range<usize>) -> Option<(usize, Range<usize>)> {
        let target = document.resolve(&citation(document, bytes))?;
        let mark = target.mark?;
        Some((mark.block.index, mark.range))
    }

    #[test]
    fn a_quote_ending_in_whitespace_before_another_cell_is_painted_in_its_own() {
        // Lane 13 round 8, R33: the selection ends in a no-break space at the end of a cell, which
        // JavaScript collapses with the line feed after it, so the quote matched across the cells'
        // seam and no cell held it: the jump warned that the quote had changed and painted nothing.
        let document = cells(&["Lead words here\u{a0}", "Witness"]);
        let first = 0.."Lead words here\u{a0}".len();
        assert_eq!(painted(&document, first.clone()), Some((0, first)));
        // The next cell's own start is not taken either, with the quote that ends in a space inside
        // it (a run of two collapses to one, and the quote holds the first).
        let document = cells(&["Lead", "Witness  ", "Tail"]);
        let start = "Lead\n".len();
        assert_eq!(
            painted(&document, start..start + "Witness ".len()),
            Some((1, 0.."Witness ".len()))
        );
    }

    #[test]
    fn a_quote_starting_in_whitespace_after_another_cell_is_painted_in_its_own() {
        // The same at the other end: the line feed that joins the cells and the no-break space that
        // starts the cell are one run.
        let document = cells(&["Lead", "\u{a0}Witness"]);
        let second = "Lead\n".len()..document.text.len();
        assert_eq!(
            painted(&document, second),
            Some((1, 0.."\u{a0}Witness".len()))
        );
    }

    #[test]
    fn a_quote_starting_in_whitespace_paints_only_what_it_holds_of_the_run() {
        // R34: a selection that begins at the last of three spaces painted all three, and one that
        // ends at the first of two painted both.
        let document = cells(&["n001   a/n002   tail"]);
        let at = "n001  ".len();
        assert_eq!(
            painted(&document, at..at + " a/n002".len()),
            Some((0, at..at + " a/n002".len()))
        );
        let at = "n001   a/n002".len();
        assert_eq!(
            painted(&document, "n001   ".len()..at + 1),
            Some((0, "n001   ".len()..at + 1))
        );
        // Whole runs, and quotes with none at their ends, are painted as they were.
        for (text, bytes) in [("a  b  c", 0..7), ("a  b  c", 3..4), ("a b c", 0..5)] {
            let document = cells(&[text]);
            assert_eq!(
                painted(&document, bytes.clone()),
                Some((0, bytes)),
                "{text:?}"
            );
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn citation_pending_jump_expires_after_leaving_an_unmounted_destination() {
        let mut app = Headless::start(EngineConfig {
            ui_sets: crate::registries(),
            ..EngineConfig::new(Root::of::<CitationPendingFixture>())
        })
        .unwrap();
        app.wait_for("id:queue-jump").unwrap();
        app.press("id:queue-jump").unwrap();
        app.press("id:leave-target").unwrap();
        app.press("id:return-target").unwrap();
        app.next_frame(nsh_testing::WAIT).unwrap();
        assert!(app.screen().shows("No request"));
    }
}
