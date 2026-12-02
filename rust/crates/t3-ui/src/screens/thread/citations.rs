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

const ATTACHMENT_CHAR: char = '\u{fffc}';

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
    blocks: Vec<(BlockId, Range<usize>, Option<SelectionLayout>)>,
}

impl CitationDocument {
    pub fn add(&mut self, block: BlockId, rendered: &str) {
        self.add_text(block, rendered, Some(SelectionLayout::default()));
    }

    pub fn add_markdown(&mut self, block: BlockId, document: &Document) {
        let rendered = document.plain_text();
        self.add_text(
            block,
            &rendered,
            SelectionLayout::checked(document, &rendered),
        );
    }

    fn add_text(&mut self, block: BlockId, rendered: &str, layout: Option<SelectionLayout>) {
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
        let layout = layout.as_ref()?;
        let slice = layout.highlightable(layout.locate(rendered, selection)?)?;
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
        let (block, cell, layout) = self
            .blocks
            .iter()
            .find(|(_, cell, _)| cell.start <= range.start && range.end <= cell.end)?;
        let local_range = range.start - cell.start..range.end - cell.start;
        Some(CitationMark {
            block: block.clone(),
            rendered: self.text[cell.clone()].into(),
            range: layout.as_ref()?.highlightable(local_range)?,
        })
    }
}

// Cite only constructs whose native copy offsets we can map back to the source.
fn supports_citation(document: &Document, rendered: &str) -> bool {
    // NSH omits object replacement characters from copy, even in literal text.
    !rendered.contains(ATTACHMENT_CHAR)
        && document.footnotes.is_empty()
        && supported_blocks(&document.blocks)
}

fn supported_blocks(blocks: &[Block]) -> bool {
    !blocks.is_empty()
        && blocks.iter().all(|block| {
            !block.plain_text().is_empty()
                && match block {
                    Block::Paragraph { content } | Block::Heading { content, .. } => {
                        supported_inlines(content)
                    }
                    // The canonical text trims trailing newlines. The code view copies them.
                    Block::CodeBlock(code) => !code.code.ends_with('\n'),
                    Block::Blockquote { children, .. } => supported_blocks(children),
                    Block::List { items, .. } => {
                        items.iter().all(|item| supported_blocks(&item.children))
                    }
                    _ => false,
                }
        })
}

fn supported_inlines(inlines: &[Inline]) -> bool {
    inlines.iter().all(|inline| match inline {
        Inline::Text { .. } | Inline::Code { .. } | Inline::Keyboard { .. } | Inline::Break => true,
        Inline::Link { url, content, .. } => {
            (url.starts_with('#') || url.starts_with("mailto:")) && supported_inlines(content)
        }
        Inline::Custom(node) => node.name == "markdown-file-link" && node.content.is_empty(),
        // The shared accessor names only the known wrappers. Unknown inlines have no entry.
        _ => inline_content(inline).is_some_and(supported_inlines),
    })
}

#[derive(Default)]
struct SelectionLayout {
    copy: SelectionCopy,
    markers: Vec<String>,
    code_ranges: Vec<Range<usize>>,
    adjusted: bool,
}

impl SelectionLayout {
    fn checked(document: &Document, rendered: &str) -> Option<Self> {
        if !supports_citation(document, rendered) {
            return None;
        }
        let mut layout = Self::default();
        let end = layout.blocks(&document.blocks, rendered, 0, "\n\n", 0)?;
        (end == rendered.len()).then_some(layout)
    }

    // Code blocks can share a prose cell. Their own renderer does not paint
    // citation spans, so only selections outside their bodies can be cited.
    fn highlightable(&self, range: Range<usize>) -> Option<Range<usize>> {
        (!self
            .code_ranges
            .iter()
            .any(|code| code.start < range.end && range.start < code.end))
        .then_some(range)
    }

    fn blocks(
        &mut self,
        blocks: &[Block],
        source: &str,
        mut at: usize,
        separator: &str,
        depth: usize,
    ) -> Option<usize> {
        self.adjusted |= blocks.len() > 1;
        for (index, block) in blocks.iter().enumerate() {
            if index > 0 {
                at = source_end(source, at, separator)?;
                self.copy.separator('\n');
            }
            at = match block {
                Block::List {
                    items,
                    ordered,
                    start,
                    ..
                } => {
                    self.adjusted = true;
                    let mut item_at = at;
                    for (index, item) in items.iter().enumerate() {
                        if index > 0 {
                            item_at = source_end(source, item_at, "\n")?;
                            self.copy.separator('\n');
                        }
                        if item.checked == Some(true) {
                            self.push_marker("✓".into());
                            self.copy.separator('\t');
                        }
                        item_at = self.blocks(&item.children, source, item_at, "\n", depth + 1)?;
                        if item.checked.is_none() {
                            let marker = if *ordered {
                                format!("{}.", u64::from(*start) + index as u64)
                            } else {
                                ["•", "◦", "▪"][depth.min(2)].into()
                            };
                            self.copy.separator('\t');
                            self.push_marker(marker);
                        }
                    }
                    item_at
                }
                Block::Blockquote { children, alert } => {
                    if let Some(alert) = alert {
                        use nsh_base::text_view::Alert;
                        self.adjusted = true;
                        let glyph = match alert {
                            Alert::Note | Alert::Important => "i",
                            Alert::Tip => "✓",
                            _ => "!",
                        };
                        self.push_marker(glyph.into());
                        self.copy.separator('\t');
                    }
                    self.blocks(children, source, at, "\n\n", depth)?
                }
                Block::Paragraph { content } | Block::Heading { content, .. }
                    if has_custom_inline(content) =>
                {
                    self.adjusted = true;
                    // The outer NSH text copies its own runs first, skipping attachments.
                    // Child views come after it in native traversal, even inside a line.
                    let mut children = Vec::new();
                    let outer_start = self.copy.text.len();
                    self.copy.inlines(content, at, &mut children);
                    // An empty outer text view still contributes a native separator.
                    if self.copy.text[outer_start..].trim().is_empty() {
                        return None;
                    }
                    for (at, text) in children {
                        self.copy.separator('\t');
                        self.copy.push(at, &text);
                    }
                    source_end(source, at, &block.plain_text())?
                }
                Block::CodeBlock(_) => {
                    let rendered = block.plain_text();
                    let end = source_end(source, at, &rendered)?;
                    self.code_ranges.push(at..end);
                    self.copy.push(at, &rendered);
                    end
                }
                _ => {
                    let rendered = block.plain_text();
                    self.copy.push(at, &rendered);
                    source_end(source, at, &rendered)?
                }
            };
        }
        Some(at)
    }

    fn push_marker(&mut self, marker: String) {
        self.copy.text.push_str(&marker);
        self.markers.push(marker);
    }

    fn locate(&self, rendered: &str, selection: &TextSelectionEvent) -> Option<Range<usize>> {
        let from = selection.start? as usize;
        let len = utf16_len(&selection.text);
        let exact = |text: &str, from: usize| {
            let start = utf16_byte_offset(text, from)?;
            let end = utf16_byte_offset(text, from.checked_add(len)?)?;
            (text.get(start..end)? == selection.text).then_some(start..end)
        };
        if !self.adjusted {
            return exact(rendered, from);
        }
        let copy_range = exact(&self.copy.text, from).or_else(|| {
            // Web counts the text before the range and omits the separator
            // when the range starts exactly at the next text view.
            let start = utf16_byte_offset(&self.copy.text, from)?;
            if self.copy.text[start..].starts_with(['\t', '\n'])
                && self
                    .copy
                    .spans
                    .iter()
                    .any(|(span, _)| span.start == start + 1)
            {
                return exact(&self.copy.text, from + 1);
            }
            None
        });
        if let Some(range) = copy_range {
            return self.copy.project(range, rendered);
        }

        // Platform separators can differ after wrapping, and web can report
        // an attachment placeholder. Keep word boundaries when aligning.
        let selected = selection
            .text
            .split(['\t', '\n'])
            .filter(|part| !self.markers.iter().any(|marker| marker == part.trim()))
            .collect::<Vec<_>>()
            .join(" ");
        let (needle, _) = normalized_selection(&selected);
        let needle = needle.trim();
        if needle.is_empty() || self.markers.iter().any(|marker| marker == needle) {
            return None;
        }
        let (text, offsets) = normalized_selection(rendered);
        let first = text.find(needle)?;
        // When no native position can be validated, never guess between matches.
        if text[first + needle.chars().next()?.len_utf8()..].contains(needle) {
            return None;
        }
        let start = offsets[first];
        let last = first + needle.len() - needle.chars().next_back()?.len_utf8();
        let end = offsets[last];
        Some(start..end + rendered[end..].chars().next()?.len_utf8())
    }
}

// Compare each contribution at its exact byte boundary in Document::plain_text.
fn source_end(source: &str, start: usize, contribution: &str) -> Option<usize> {
    source.get(start..)?.strip_prefix(contribution)?;
    Some(start + contribution.len())
}

#[derive(Default)]
struct SelectionCopy {
    text: String,
    spans: Vec<(Range<usize>, usize)>,
}

impl SelectionCopy {
    fn push(&mut self, rendered_at: usize, text: &str) {
        let start = self.text.len();
        self.text.push_str(text);
        if !text.is_empty() {
            self.spans.push((start..self.text.len(), rendered_at));
        }
    }

    fn separator(&mut self, separator: char) {
        if !self.text.is_empty() {
            self.text.push(separator);
        }
    }

    fn inlines(&mut self, content: &[Inline], mut at: usize, children: &mut Vec<(usize, String)>) {
        for inline in content {
            let text = inline.plain_text();
            if let Some(content) = inline_content(inline) {
                self.inlines(content, at, children);
            } else if matches!(inline, Inline::Custom(_)) {
                children.push((at, text.clone()));
            } else {
                self.push(at, &text);
            }
            at += text.len();
        }
    }

    fn project(&self, range: Range<usize>, rendered: &str) -> Option<Range<usize>> {
        let mut selected = self
            .spans
            .iter()
            .filter_map(|(span, at)| {
                let start = range.start.max(span.start);
                let end = range.end.min(span.end);
                (start < end).then(|| {
                    (
                        start..end,
                        at + (start - span.start)..at + (end - span.start),
                    )
                })
            })
            .collect::<Vec<_>>();
        if selected
            .iter()
            .any(|(copy, source)| rendered.get(source.clone()) != self.text.get(copy.clone()))
        {
            return None;
        }
        selected.sort_unstable_by_key(|(_, range)| range.start);
        let mut selected = selected.into_iter().map(|(_, range)| range);
        let mut result = selected.next()?;
        for range in selected {
            if result.end < range.start && !rendered[result.end..range.start].trim().is_empty() {
                return None;
            }
            result.end = result.end.max(range.end);
        }
        Some(result)
    }
}

fn normalized_selection(text: &str) -> (String, Vec<usize>) {
    let mut result = String::new();
    let mut offsets = Vec::new();
    for (offset, ch) in text.char_indices() {
        if ch == ATTACHMENT_CHAR || (ch.is_whitespace() && result.ends_with(' ')) {
            continue;
        }
        let ch = if ch.is_whitespace() { ' ' } else { ch };
        result.push(ch);
        offsets.extend(std::iter::repeat_n(offset, ch.len_utf8()));
    }
    (result, offsets)
}

fn inline_content(inline: &Inline) -> Option<&[Inline]> {
    match inline {
        Inline::Strong { content }
        | Inline::Emphasis { content }
        | Inline::Strikethrough { content }
        | Inline::Underline { content }
        | Inline::Highlight { content, .. }
        | Inline::Superscript { content }
        | Inline::Subscript { content }
        | Inline::Small { content }
        | Inline::Link { content, .. } => Some(content),
        _ => None,
    }
}

fn has_custom_inline(content: &[Inline]) -> bool {
    content.iter().any(|inline| {
        matches!(inline, Inline::Custom(_)) || inline_content(inline).is_some_and(has_custom_inline)
    })
}

/// Use the same text as NSH selection and keep formatting around the marked inline fragments.
pub(super) fn mark_document(document: &mut Document, mark: &CitationMark) -> bool {
    if document.plain_text() != mark.rendered
        || SelectionLayout::checked(document, &mark.rendered)
            .and_then(|layout| layout.highlightable(mark.range.clone()))
            .is_none()
    {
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
                            // Code and keyboard styles paint their own background. The
                            // selected fragment uses the citation background instead.
                            content: vec![Inline::text(quote)],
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

#[cfg(test)]
mod tests {
    use super::*;
    use nsh_engine::{EngineConfig, Root};
    use nsh_testing::Headless;
    use t3_client::types::{EnvironmentId, ThreadId};

    #[test]
    fn citation_declines_a_footnote_body_without_inline_references() {
        let mut document = crate::screens::thread::markdown::base::parse_chat_markdown(
            "Quote[^n]\n\n[^n]: detail",
            false,
            true,
            &Default::default(),
        );
        assert_eq!(document.footnotes.len(), 1);
        document.blocks = vec![Block::paragraph(vec![Inline::text("Quote")])];
        assert!(supported_blocks(&document.blocks));
        assert!(!supports_citation(&document, &document.plain_text()));
    }

    #[test]
    fn citation_declines_footnote_reference_even_without_a_footnote_body() {
        let document = Document::new(vec![Block::paragraph(vec![Inline::FootnoteReference {
            label: "note".into(),
            index: 1,
        }])]);
        assert!(!supports_citation(&document, &document.plain_text()));
    }

    #[test]
    fn citation_unknown_extensions_decline_even_with_plain_children() {
        use nsh_base::text_view::CustomNode;

        let inline = Inline::Custom(CustomNode::new("new-inline").with_text("quote"));
        assert!(!supported_inlines(&[inline]));
        let block = Block::Custom(CustomNode::new("new-block").with_text("quote"));
        assert!(!supported_blocks(&[block]));
    }

    #[test]
    fn citation_does_not_partially_paint_a_range_crossing_nested_code() {
        let mut source = crate::screens::thread::markdown::base::parse_chat_markdown(
            "> ```txt\n> code body\n> ```\n> \n> prose",
            false,
            false,
            &Default::default(),
        );
        let original = source.clone();
        let rendered = source.plain_text();
        let range = 0..rendered.len();
        let selector = create_assistant_text_selector(&rendered, 0, utf16_len(&rendered)).unwrap();
        let citation = AssistantCitation {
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
        };
        let block = BlockId {
            message_id: "row".into(),
            index: 0,
        };
        let mut document = CitationDocument::default();
        document.add_markdown(block.clone(), &source);
        assert_eq!(
            resolve_assistant_text(&rendered, &citation),
            Some(range.clone())
        );
        assert!(document.resolve(&citation).is_none());

        assert!(!mark_document(
            &mut source,
            &CitationMark {
                block,
                rendered,
                range
            }
        ));
        assert_eq!(source, original);
    }

    #[test]
    fn citation_layout_requires_canonical_block_boundaries_and_full_coverage() {
        let document = Document::new(vec![
            Block::paragraph(vec![Inline::text(String::from("first"))]),
            Block::paragraph(vec![Inline::text(String::from("second"))]),
        ]);
        assert!(SelectionLayout::checked(&document, &document.plain_text()).is_some());
        assert!(SelectionLayout::checked(&document, "First\n\nsecond").is_none());
        assert!(SelectionLayout::checked(&document, "first\t\nsecond").is_none());
        assert!(SelectionLayout::checked(&document, "first\n\nsecond extra").is_none());
    }

    #[test]
    fn citation_filter_declines_blocks_with_empty_canonical_text() {
        use crate::screens::thread::markdown::base::parse_chat_markdown;

        for source in ["# [](#anchor)", "<pre></pre>", "<ul></ul>", "> [](#anchor)"] {
            let document = parse_chat_markdown(source, false, true, &Default::default());
            assert!(!document.blocks.is_empty(), "{source:?}");
            assert!(document.plain_text().is_empty(), "{source:?}");
            assert!(!supported_blocks(&document.blocks), "{source:?}");
        }
    }

    #[test]
    fn citation_web_separator_skip_requires_a_new_copy_span() {
        let rendered = "before\nword\nword";
        let mut copy = SelectionCopy::default();
        copy.push(0, rendered);
        let layout = SelectionLayout {
            copy,
            adjusted: true,
            ..SelectionLayout::default()
        };
        let mut selection = TextSelectionEvent::default();
        selection.start = Some(6);
        selection.text = "word".into();
        assert_eq!(layout.locate(rendered, &selection), None);
    }

    #[test]
    fn citation_projection_requires_the_same_source_text() {
        let mut copy = SelectionCopy::default();
        copy.push(0, "quote");
        assert_eq!(copy.project(0..5, "other source"), None);
    }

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
