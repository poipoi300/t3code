//! A selection belongs to one mounted assistant cell. Its citation uses the rendered
//! message's coordinates, which survive virtualization and can be shared with the web.
use std::{ops::Range, rc::Rc, time::Duration};

use nsh_base::text_view::{Block, Document, Inline};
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
}

// Cross-thread activation is consumed by the destination workspace on mount.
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
        let request = pending
            .get_untracked()
            .0
            .filter(|citation| source_thread(citation) == key);
        if request.is_some() {
            pending.set(PendingCitation::default());
        }
        Self {
            key,
            request: signal_with(request, SignalEquals::Never),
            insert: stored(None),
            mark: signal(None),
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
                pending.set(PendingCitation(Some(Rc::new(citation.clone()))));
                nav.open(Route::Thread(target));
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CitationMark {
    pub block: BlockId,
    // Validate again against the cell's current text before rendering a retained mark.
    pub rendered: String,
    pub range: Range<usize>,
}

#[derive(Default)]
pub(super) struct CitationDocument {
    text: String,
    blocks: Vec<(BlockId, Range<usize>)>,
}

impl CitationDocument {
    pub fn add(&mut self, block: BlockId, rendered: &str) {
        if rendered.is_empty() {
            return;
        }
        if !self.text.is_empty() {
            self.text.push('\n');
        }
        let start = self.text.len();
        self.text.push_str(rendered);
        self.blocks.push((block, start..self.text.len()));
    }

    pub fn capture(
        &self,
        key: &ThreadKey,
        message_id: MessageId,
        block: &BlockId,
        selection: &TextSelectionEvent,
    ) -> Option<AssistantCitation> {
        let (_, range) = self.blocks.iter().find(|(id, _)| id == block)?;
        let rendered = &self.text[range.clone()];
        let from = selection.start? as usize;
        let to = from.checked_add(utf16_len(&selection.text))?;
        let start = t3_client::thread_views::document::utf16_byte_offset(rendered, from)?;
        let end = t3_client::thread_views::document::utf16_byte_offset(rendered, to)?;
        if rendered.get(start..end)? != selection.text {
            return None;
        }
        let offset = utf16_len(&self.text[..range.start]);
        let selector = create_assistant_text_selector(&self.text, offset + from, offset + to)?;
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

    pub fn resolve(&self, citation: &AssistantCitation) -> Option<CitationMark> {
        let range = resolve_assistant_text(&self.text, citation)?;
        let (block, cell) = self
            .blocks
            .iter()
            .find(|(_, cell)| cell.start <= range.start && range.end <= cell.end)?;
        Some(CitationMark {
            block: block.clone(),
            rendered: self.text[cell.clone()].into(),
            range: range.start - cell.start..range.end - cell.start,
        })
    }
}

/// Use the same text as NSH selection and keep formatting around the marked inline fragments.
pub(super) fn mark_document(document: &mut Document, mark: &CitationMark) -> bool {
    if document.plain_text() != mark.rendered {
        return false;
    }
    highlight_blocks(&mut document.blocks, &mark.range, 0, 2)
}

fn highlight_blocks(
    blocks: &mut [Block],
    range: &Range<usize>,
    start: usize,
    separator: usize,
) -> bool {
    let mut offset = start;
    let mut marked = false;
    for block in blocks {
        let len = block.plain_text().len();
        if range.start < offset + len && offset < range.end {
            marked |= match block {
                Block::Paragraph { content } | Block::Heading { content, .. } => {
                    highlight_inlines(content, range, offset)
                }
                Block::Blockquote { children, .. } => highlight_blocks(children, range, offset, 2),
                Block::List { items, .. } => {
                    let mut at = offset;
                    let mut marked = false;
                    for item in items {
                        marked |= highlight_blocks(&mut item.children, range, at, 1);
                        at += item
                            .children
                            .iter()
                            .map(|block| block.plain_text().len() + 1)
                            .sum::<usize>();
                    }
                    marked
                }
                _ => false,
            };
        }
        // Inline decoration leaves the source length unchanged.
        offset += len + separator;
    }
    marked
}

fn highlight_inlines(inlines: &mut Vec<Inline>, range: &Range<usize>, mut offset: usize) -> bool {
    let mut marked = false;
    *inlines = std::mem::take(inlines)
        .into_iter()
        .flat_map(|mut inline| {
            let len = inline.plain_text().len();
            let start = offset;
            offset += len;
            if range.start >= start + len || start >= range.end {
                return vec![inline];
            }
            let fragment: fn(&str) -> Inline = match &inline {
                Inline::Code { .. } => |part| Inline::Code { code: part.into() },
                Inline::Keyboard { .. } => |part| Inline::Keyboard { text: part.into() },
                _ => |part| Inline::text(part),
            };
            match &mut inline {
                Inline::Strong { content }
                | Inline::Emphasis { content }
                | Inline::Strikethrough { content }
                | Inline::Underline { content }
                | Inline::Highlight { content, .. }
                | Inline::Superscript { content }
                | Inline::Subscript { content }
                | Inline::Small { content }
                | Inline::Link { content, .. } => {
                    marked |= highlight_inlines(content, range, start);
                }
                Inline::Text { text } | Inline::Code { code: text } | Inline::Keyboard { text } => {
                    let from = range.start.saturating_sub(start);
                    let to = (range.end - start).min(len);
                    if let (Some(before), Some(quote), Some(after)) =
                        (text.get(..from), text.get(from..to), text.get(to..))
                    {
                        marked = true;
                        let highlight = Inline::Highlight {
                            color: None,
                            content: vec![fragment(quote)],
                        };
                        return (!before.is_empty())
                            .then(|| fragment(before))
                            .into_iter()
                            .chain([highlight])
                            .chain((!after.is_empty()).then(|| fragment(after)))
                            .collect();
                    }
                }
                _ => {}
            }
            vec![inline]
        })
        .collect();
    marked
}

pub(super) fn selection_toolbar(
    child: AnyElement,
    citations: ThreadCitations,
    capture: impl Fn(&TextSelectionEvent) -> Option<AssistantCitation> + 'static,
) -> AnyElement {
    let capture = Rc::new(capture);
    let selected = signal(None::<(TextSelectionEvent, Bounds<Points>, AssistantCitation)>);
    let cite_button = element_ref();
    let click_capture = capture.clone();
    let focused = signal(false);
    let nav = use_context::<Navigator>();
    let key = citations.key.clone();
    effect(move || {
        let foreground = nav.is_none_or(|nav| nav.top() == Route::Thread(key.clone()));
        if foreground
            && !focused.get()
            && selected.with(|selected| {
                selected.as_ref().is_some_and(|(event, _, _)| {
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
        .test_id("assistant-citation-source")
        .selectable(true)
        .on_text_selection_change(move |event: &TextSelectionEvent| {
            if event.text.is_empty() && focused.get_untracked() {
                return;
            }
            let next = event.page_bounds.and_then(|bounds| {
                Some((event.clone(), bounds, capture(event)?))
            });
            selected.set(next);
        })
        .child(child)
        .child(dynamic(move || {
            let (selection, bounds, citation) = selected.get()?;
            let too_long = utf16_len(&selection.text) > ASSISTANT_CITATION_MAX_TEXT_LENGTH;
            let capture = click_capture.clone();
            let insert = citations.insert;
            Some(untracked(|| {
                overlay()
                    .anchor_bounds(move || bounds)
                    .placement(Placement::Top)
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
