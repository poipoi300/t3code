//! A selection belongs to one mounted assistant cell. Its citation uses the rendered
//! message's coordinates, which survive virtualization and can be shared with the web.
use std::{ops::Range, rc::Rc, time::Duration};

use nsh_base::text_view::{Block, Document, Inline};
use nsh_core::prelude::*;
use t3_client::{
    thread_views::{
        composer::reply::{create_assistant_text_selector, resolve_assistant_text},
        document::{utf16_byte_offset, utf16_len},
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
    blocks: Vec<(BlockId, Range<usize>, SelectionLayout)>,
}

impl CitationDocument {
    pub fn add(&mut self, block: BlockId, rendered: &str) {
        self.add_text(block, rendered, SelectionLayout::default());
    }

    pub fn add_markdown(&mut self, block: BlockId, document: &Document) {
        let mut layout = SelectionLayout::default();
        layout.scan(&document.blocks);
        self.add_text(block, &document.plain_text(), layout);
    }

    fn add_text(&mut self, block: BlockId, rendered: &str, layout: SelectionLayout) {
        if rendered.is_empty() {
            return;
        }
        if !self.text.is_empty() {
            self.text.push('\n');
        }
        let start = self.text.len();
        self.text.push_str(rendered);
        self.blocks.push((block, start..self.text.len(), layout));
    }

    pub fn capture(
        &self,
        key: &ThreadKey,
        message_id: MessageId,
        block: &BlockId,
        selection: &TextSelectionEvent,
    ) -> Option<AssistantCitation> {
        let (_, range, layout) = self.blocks.iter().find(|(id, ..)| id == block)?;
        let rendered = &self.text[range.clone()];
        let slice = layout.locate(rendered, selection)?;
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

    pub fn resolve(&self, citation: &AssistantCitation) -> Option<CitationMark> {
        let range = resolve_assistant_text(&self.text, citation)?;
        let (block, cell, _) = self
            .blocks
            .iter()
            .find(|(_, cell, _)| cell.start <= range.start && range.end <= cell.end)?;
        Some(CitationMark {
            block: block.clone(),
            rendered: self.text[cell.clone()].into(),
            range: range.start - cell.start..range.end - cell.start,
        })
    }
}

#[derive(Default)]
struct SelectionLayout {
    lists: bool,
    alerts: bool,
    separate_views: bool,
}

impl SelectionLayout {
    fn scan(&mut self, blocks: &[Block]) {
        self.separate_views |= blocks.len() > 1;
        for block in blocks {
            match block {
                Block::List { items, .. } => {
                    self.lists = true;
                    for item in items {
                        self.scan(&item.children);
                    }
                }
                Block::Blockquote { children, alert } => {
                    self.alerts |= alert.is_some();
                    self.scan(children);
                }
                Block::Paragraph { content } | Block::Heading { content, .. } => {
                    self.separate_views |= has_custom_inline(content);
                }
                _ => {}
            }
        }
    }

    fn locate(&self, rendered: &str, selection: &TextSelectionEvent) -> Option<Range<usize>> {
        let from = selection.start? as usize;
        let exact = || {
            let start = utf16_byte_offset(rendered, from)?;
            let end = utf16_byte_offset(rendered, from.checked_add(utf16_len(&selection.text))?)?;
            (rendered.get(start..end)? == selection.text).then_some(start..end)
        };
        if !(self.lists || self.alerts || self.separate_views) {
            return exact();
        }

        // NSH copies adjacent text views with tabs or newlines and includes list/alert
        // glyphs. A native offset in this layout cannot safely distinguish repeated matches.
        let mut needle = String::new();
        for part in selection.text.split_inclusive('\t') {
            let (before, last) = part.rsplit_once('\n').unwrap_or(("", part));
            needle.extend(before.chars().filter(|ch| selection_character(*ch)));
            if !last.ends_with('\t') || !self.marker(last.trim()) {
                needle.extend(last.chars().filter(|ch| selection_character(*ch)));
            }
        }
        if needle.is_empty() || self.marker(selection.text.trim()) {
            return None;
        }
        let compact: String = rendered
            .chars()
            .filter(|ch| selection_character(*ch))
            .collect();
        let first = compact.find(&needle)?;
        // Search from the following character to detect overlapping duplicates too.
        if compact[first + needle.chars().next()?.len_utf8()..].contains(&needle) {
            return None;
        }
        if let Some(range) = exact() {
            return Some(range);
        }

        let mut offset = 0;
        let mut start = None;
        for (byte, ch) in rendered
            .char_indices()
            .filter(|(_, ch)| selection_character(*ch))
        {
            if offset == first {
                start = Some(byte);
            }
            offset += ch.len_utf8();
            if offset == first + needle.len() {
                return Some(start?..byte + ch.len_utf8());
            }
        }
        None
    }

    fn marker(&self, text: &str) -> bool {
        (self.alerts && matches!(text, "i" | "!" | "✓"))
            || (self.lists
                && (matches!(text, "•" | "◦" | "▪" | "✓")
                    || text.strip_suffix('.').is_some_and(|ordinal| {
                        !ordinal.is_empty() && ordinal.bytes().all(|byte| byte.is_ascii_digit())
                    })))
    }
}

fn selection_character(ch: char) -> bool {
    !ch.is_whitespace() && ch != '\u{fffc}'
}

fn has_custom_inline(content: &[Inline]) -> bool {
    content.iter().any(|inline| match inline {
        Inline::Custom(_) => true,
        Inline::Strong { content }
        | Inline::Emphasis { content }
        | Inline::Strikethrough { content }
        | Inline::Underline { content }
        | Inline::Highlight { content, .. }
        | Inline::Superscript { content }
        | Inline::Subscript { content }
        | Inline::Small { content }
        | Inline::Link { content, .. } => has_custom_inline(content),
        _ => false,
    })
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
                Inline::Custom(node) if !node.content.is_empty() => {
                    marked |= highlight_inlines(&mut node.content, range, start);
                }
                Inline::Custom(node)
                    if matches!(
                        node.name.as_str(),
                        "markdown-file-link" | "markdown-file-chip-label"
                    ) =>
                {
                    let from = range.start.saturating_sub(start);
                    let to = (range.end - start).min(len);
                    node.attributes
                        .insert("citation-highlight-start".into(), from.to_string());
                    node.attributes
                        .insert("citation-highlight-end".into(), to.to_string());
                    marked = true;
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
