//! Selection-driven Markdown source rewrites over editor-independent document trees.
use super::editor::{
    children, marks, name, node_size, serialize_document, splice_inline_all, textblocks,
    transform_marks_all,
};
use crate::thread_views::{
    document::{Selection, utf16_byte_offset, utf16_len},
    rich_text::inline_markdown_unit_marks,
    text_scan::Utf16Offsets,
};
use serde_json::{Value, json};

pub const SOURCE_MARK: &str = "markdownSource";
const STYLE_MARKS: [&str; 4] = ["bold", "italic", "strike", "code"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub from: usize,
    pub to: usize,
}
impl Range {
    fn touches(self, selection: Selection) -> bool {
        if selection.collapsed() {
            selection.head >= self.from && selection.head <= self.to
        } else {
            selection.from() < self.to && selection.to() > self.from
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rewrite {
    pub document: Value,
    pub selection: Selection,
    pub revealed: Vec<Range>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorSelection {
    Text(Selection),
    Node(usize),
    All,
}
impl EditorSelection {
    pub fn range(self, document: &Value) -> Selection {
        match self {
            Self::Text(selection) => selection,
            Self::Node(position) => Selection {
                anchor: position,
                head: position + node_at(document, position).map_or(0, node_size),
            },
            Self::All => Selection {
                anchor: 0,
                head: children(document).iter().map(node_size).sum(),
            },
        }
    }
}
fn node_at(document: &Value, position: usize) -> Option<&Value> {
    let mut start = 0;
    for child in children(document) {
        let end = start + node_size(child);
        if start == position {
            return Some(child);
        }
        if position > start && position < end {
            return node_at(child, position - start - 1);
        }
        start = end;
    }
    None
}
pub struct SelectedRewrite {
    pub document: Value,
    pub selection: EditorSelection,
    pub revealed: Vec<Range>,
}
pub fn normalize_selection(
    document: &Value,
    selection: EditorSelection,
    typed: bool,
    takes_before: bool,
) -> SelectedRewrite {
    let collapsed = collapse(document, selection.range(document), true);
    let range = match selection {
        EditorSelection::All => EditorSelection::All.range(&collapsed.document),
        EditorSelection::Node(_) => {
            EditorSelection::Node(collapsed.selection.from()).range(&collapsed.document)
        }
        EditorSelection::Text(_) => collapsed.selection,
    };
    let next = reveal_kind(
        &collapsed.document,
        range,
        typed,
        takes_before,
        matches!(selection, EditorSelection::Node(_)),
    );
    let selection = match selection {
        EditorSelection::All => EditorSelection::All,
        EditorSelection::Node(_) => {
            if node_at(&next.document, next.selection.anchor).is_some() {
                EditorSelection::Node(next.selection.anchor)
            } else {
                EditorSelection::Text(next.selection)
            }
        }
        EditorSelection::Text(_) => EditorSelection::Text(next.selection),
    };
    let revealed = source_regions(&next.document);
    SelectedRewrite {
        document: next.document,
        selection,
        revealed,
    }
}

fn has_source(node: &Value) -> bool {
    node.get("marks")
        .and_then(Value::as_array)
        .is_some_and(|marks| marks.iter().any(|mark| mark["type"] == SOURCE_MARK))
}
fn set_source(node: &mut Value) {
    let mut kept = node
        .get("marks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    kept.retain(|mark| {
        !STYLE_MARKS.contains(&mark["type"].as_str().unwrap_or_default())
            && mark["type"] != SOURCE_MARK
    });
    kept.push(json!({"type": SOURCE_MARK}));
    node["marks"] = kept.into();
}
fn source_text(text: &str) -> Value {
    json!({"type":"text", "text":text, "marks":[{"type":SOURCE_MARK}]})
}
fn slice(text: &str, from: usize, to: usize) -> Option<&str> {
    text.get(utf16_byte_offset(text, from)?..utf16_byte_offset(text, to)?)
}

pub fn source_regions(document: &Value) -> Vec<Range> {
    let mut result = Vec::<Range>::new();
    for (start, block) in textblocks(document) {
        let mut pos = start;
        let mut previous = false;
        for child in children(&block) {
            let end = pos + node_size(child);
            if has_source(child) {
                if previous {
                    if let Some(last) = result.last_mut() {
                        last.to = end;
                    }
                } else {
                    result.push(Range { from: pos, to: end });
                }
            }
            previous = has_source(child);
            pos = end;
        }
    }
    result
}

/// A document's textblocks with where each child ends, so that looking at one range does not walk
/// every range before it.
struct Blocks(Vec<Block>);
struct Block {
    start: usize,
    node: Value,
    ends: Vec<usize>,
}
impl Block {
    fn end(&self) -> usize {
        self.ends.last().copied().unwrap_or(self.start)
    }
}
impl Blocks {
    fn new(document: &Value) -> Self {
        Self(
            textblocks(document)
                .into_iter()
                .map(|(start, node)| {
                    let ends = children(&node)
                        .iter()
                        .scan(start, |pos, child| {
                            *pos += node_size(child);
                            Some(*pos)
                        })
                        .collect();
                    Block { start, node, ends }
                })
                .collect(),
        )
    }

    /// The inline children that hold or border `from..to`, each with where it starts and ends.
    fn around(&self, from: usize, to: usize) -> impl Iterator<Item = (usize, usize, &Value)> {
        let first = self.0.partition_point(|block| block.end() < from);
        self.0[first..]
            .iter()
            .take_while(move |block| block.start <= to)
            .flat_map(move |block| {
                let first = block.ends.partition_point(|end| *end < from);
                children(&block.node)
                    .iter()
                    .enumerate()
                    .skip(first)
                    .map(|(index, child)| {
                        let pos = index.checked_sub(1).map_or(block.start, |i| block.ends[i]);
                        (pos, block.ends[index], child)
                    })
                    .take_while(move |(pos, _, _)| *pos <= to)
            })
    }

    /// The content of `range`, which one textblock holds whole.
    fn content(&self, range: Range) -> Option<Vec<Value>> {
        let block =
            self.0
                .get(self.0.partition_point(|block| {
                    block.start + node_size(&block.node) - 2 < range.to
                }))?;
        if range.from < block.start {
            return None;
        }
        let mut result = vec![];
        for (pos, end, child) in self.around(range.from, range.to) {
            let from = range.from.max(pos);
            let to = range.to.min(end);
            if from < to {
                let mut clipped = child.clone();
                if name(child) == "text" {
                    clipped["text"] = json!(slice(child["text"].as_str()?, from - pos, to - pos)?);
                }
                result.push(clipped);
            }
        }
        Some(result)
    }

    fn adjacent_delimiters(&self, range: Range) -> Range {
        let delimiter = |ch: &char| matches!(ch, '*' | '_' | '~' | '`');
        let plain = |child: &&Value| {
            name(child) == "text"
                && child
                    .get("marks")
                    .and_then(Value::as_array)
                    .is_none_or(Vec::is_empty)
        };
        let text = |child: &Value| child["text"].as_str().unwrap_or_default().to_owned();
        let mut result = range;
        for (_, end, child) in self.around(range.from, range.from) {
            if end == range.from && plain(&child) {
                let text = text(child);
                let mut reversed = text.chars().rev().peekable();
                let mut count = 0;
                while reversed.next_if(delimiter).is_some() {
                    count += 1;
                }
                let escapes = reversed.take_while(|ch| *ch == '\\').count();
                if count > 0 && escapes % 2 == 1 {
                    count -= 1;
                }
                result.from -= count;
            }
        }
        for (pos, _, child) in self.around(range.to, range.to) {
            if pos == range.to && plain(&child) {
                result.to += text(child).chars().take_while(delimiter).count();
            }
        }
        result
    }
}

#[derive(Clone)]
struct Marker {
    at: usize,
    closing: bool,
    text: String,
}
struct StyledRange {
    range: Range,
    escaped: bool,
    markers: Vec<Marker>,
}
fn styled_ranges(document: &Value) -> Vec<StyledRange> {
    let map = serialize_document(document);
    let offsets = Utf16Offsets::new(&map.value);
    let mut result = vec![];
    let mut current: Option<StyledRange> = None;
    let mut opened = 0usize;
    for run in &map.runs {
        if run.node_name.as_deref() == Some("codeBlock") {
            continue;
        }
        if run.open_len > 0 {
            let before = &map.value[..offsets.byte(run.md_start).unwrap_or_default()];
            let escaped = before.chars().rev().take_while(|c| *c == '\\').count() % 2 == 1;
            let range = current.get_or_insert_with(|| StyledRange {
                range: Range {
                    from: run.pm_pos,
                    to: run.pm_pos,
                },
                escaped,
                markers: vec![],
            });
            range.markers.push(Marker {
                at: run.pm_pos,
                closing: false,
                text: offsets
                    .slice(run.md_start, run.md_start + run.open_len)
                    .unwrap_or_default()
                    .into(),
            });
        }
        let Some(range) = current.as_mut() else {
            continue;
        };
        range.range.to = run.pm_pos + run.doc_len;
        if run.close_len > 0 {
            let end = run.md_start + run.md_len;
            range.markers.push(Marker {
                at: range.range.to,
                closing: true,
                text: offsets
                    .slice(end - run.close_len, end)
                    .unwrap_or_default()
                    .into(),
            });
        }
        opened = (opened + run.open_len).saturating_sub(run.close_len);
        if opened == 0
            && let Some(range) = current.take()
        {
            result.push(range);
        }
    }
    result
}

fn faithful(blocks: &Blocks, styled: &StyledRange) -> bool {
    if styled.escaped || blocks.adjacent_delimiters(styled.range) != styled.range {
        return false;
    }
    let mut markers = styled.markers.clone();
    markers.sort_by_key(|marker| (marker.at, !marker.closing));
    let mut next = 0;
    let mut source = String::new();
    let mut expected = vec![];
    let mut append = |pos, text: &str, styles: Option<Vec<_>>| {
        while next < markers.len() && markers[next].at <= pos {
            let marker = &markers[next];
            source.push_str(&marker.text);
            expected.extend(std::iter::repeat_n(None, utf16_len(&marker.text)));
            next += 1;
        }
        source.push_str(text);
        expected.extend(std::iter::repeat_n(styles, utf16_len(text)));
    };
    for (pos, end, child) in blocks.around(styled.range.from, styled.range.to) {
        let from = pos.max(styled.range.from);
        let to = end.min(styled.range.to);
        if from < to {
            let value = if name(child) == "text" {
                slice(
                    child["text"].as_str().unwrap_or_default(),
                    from - pos,
                    to - pos,
                )
                .unwrap_or_default()
            } else {
                "\u{fffc}"
            };
            append(from, value, Some(marks(child)));
        }
    }
    append(styled.range.to, "", None);
    let parsed = inline_markdown_unit_marks(&source);
    parsed.len() == expected.len()
        && parsed
            .iter()
            .zip(expected)
            .all(|(left, right)| match (left, right) {
                (Some(left), Some(right)) => {
                    left.len() == right.len() && left.iter().all(|mark| right.contains(mark))
                }
                (None, None) => true,
                _ => false,
            })
}

/// A typed caret stays inside its active markers; an arriving caret stays outside.
pub fn reveal(document: &Value, selection: Selection, typed: bool, takes_before: bool) -> Rewrite {
    reveal_kind(document, selection, typed, takes_before, false)
}
fn reveal_kind(
    document: &Value,
    selection: Selection,
    typed: bool,
    takes_before: bool,
    node_selection: bool,
) -> Rewrite {
    let mut ranges: Vec<_> = styled_ranges(document)
        .into_iter()
        .filter(|range| range.range.touches(selection))
        .collect();
    // Copying the textblocks is only worth it with something to look at.
    if !ranges.is_empty() {
        let blocks = Blocks::new(document);
        ranges.retain(|range| faithful(&blocks, range));
    }
    let mut next = document.clone();
    // Where the markers go, as if each range were written from the last back and each marker
    // from its end: of two at one position, the one written later comes first.
    let mut insertions = vec![];
    let mut markers_in_order = vec![];
    for styled in ranges.iter().rev() {
        let mut markers = styled.markers.clone();
        markers.sort_by_key(|marker| (std::cmp::Reverse(marker.at), marker.closing));
        for marker in markers {
            insertions.push((marker.at, utf16_len(&marker.text), marker.closing));
            markers_in_order.push(marker);
        }
    }
    markers_in_order.reverse();
    markers_in_order.sort_by_key(|marker| marker.at);
    let mut edits: Vec<(usize, usize, Vec<Value>)> = vec![];
    for marker in markers_in_order {
        match edits.last_mut().filter(|edit| edit.0 == marker.at) {
            Some(edit) => edit.2.push(source_text(&marker.text)),
            None => edits.push((marker.at, marker.at, vec![source_text(&marker.text)])),
        }
    }
    let spans: Vec<_> = ranges
        .iter()
        .map(|styled| (styled.range.from, styled.range.to))
        .collect();
    transform_marks_all(&mut next, &spans, set_source);
    splice_inline_all(&mut next, &edits);
    // The length of all markers before each position, to place selections and ranges.
    insertions.sort_by_key(|(at, _, _)| *at);
    let before: Vec<usize> = std::iter::once(0)
        .chain(insertions.iter().scan(0, |sum, (_, length, _)| {
            *sum += length;
            Some(*sum)
        }))
        .collect();
    let map = |pos: usize| {
        let first = insertions.partition_point(|(at, _, _)| *at < pos);
        pos + before[first]
            + insertions[first..]
                .iter()
                .take_while(|(at, _, _)| *at == pos)
                .filter(|(_, _, closing)| {
                    let inside = typed
                        && selection.collapsed()
                        && if *closing {
                            takes_before
                        } else {
                            !takes_before
                        };
                    node_selection || *closing != inside
                })
                .map(|(_, length, _)| length)
                .sum::<usize>()
    };
    let revealed = ranges
        .iter()
        .map(|range| Range {
            from: range.range.from
                + before[insertions.partition_point(|(at, _, _)| *at < range.range.from)],
            to: range.range.to
                + before[insertions.partition_point(|(at, _, _)| *at <= range.range.to)],
        })
        .collect();
    Rewrite {
        document: next,
        selection: Selection {
            anchor: map(selection.anchor),
            head: map(selection.head),
        },
        revealed,
    }
}

/// What takes the place of shown source in `range` once it is read as Markdown again, and the
/// ranges of the delimiters that go.
fn collapse_region(blocks: &Blocks, range: Range) -> Option<(Vec<Value>, Vec<Range>)> {
    let content = blocks.content(range)?;
    let source: String = content
        .iter()
        .map(|node| {
            if name(node) == "text" {
                node["text"].as_str().unwrap_or_default()
            } else {
                "\u{fffc}"
            }
        })
        .collect();
    let units = inline_markdown_unit_marks(&source);
    let mut offset = 0;
    let mut replacement = vec![];
    let mut deleted = vec![];
    for mut node in content {
        let len = node_size(&node);
        // The node without its text, which each piece copies instead of the whole.
        let value = node.get_mut("text").map(Value::take).unwrap_or_default();
        let text = Utf16Offsets::new(value.as_str().unwrap_or_default());
        let mut start = 0;
        while start < len {
            let mut end = start + 1;
            while end < len && units[offset + end] == units[offset + start] {
                end += 1;
            }
            if let Some(styles) = &units[offset + start] {
                let mut part = node.clone();
                if name(&node) == "text" {
                    part["text"] = json!(text.slice(start, end).unwrap_or_default());
                }
                let mut node_marks = part
                    .get("marks")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                node_marks.retain(|mark| mark["type"] != SOURCE_MARK);
                for style in styles {
                    let mark = match style {
                        crate::thread_views::rich_text::Mark::Bold => "bold",
                        crate::thread_views::rich_text::Mark::Italic => "italic",
                        crate::thread_views::rich_text::Mark::Strike => "strike",
                        crate::thread_views::rich_text::Mark::Code => "code",
                    };
                    if !node_marks.iter().any(|value| value["type"] == mark) {
                        node_marks.push(json!({"type":mark}));
                    }
                }
                if node_marks.is_empty() {
                    if let Some(object) = part.as_object_mut() {
                        object.remove("marks");
                    }
                } else {
                    part["marks"] = node_marks.into();
                }
                replacement.push(part);
            } else {
                deleted.push(Range {
                    from: range.from + offset + start,
                    to: range.from + offset + end,
                });
            }
            start = end;
        }
        offset += len;
    }
    Some((replacement, deleted))
}

pub fn collapse(document: &Value, selection: Selection, keep_touched: bool) -> Rewrite {
    let sources = source_regions(document);
    if sources.is_empty() {
        return Rewrite {
            document: document.clone(),
            selection,
            revealed: vec![],
        };
    }
    let blocks = Blocks::new(document);
    let mut regions = Vec::<Range>::new();
    for range in sources {
        let range = blocks.adjacent_delimiters(range);
        if let Some(last) = regions.last_mut().filter(|last| range.from <= last.to) {
            last.to = last.to.max(range.to);
        } else {
            regions.push(range);
        }
    }
    let mut next = document.clone();
    let mut edits = vec![];
    let mut deleted: Vec<Range> = vec![];
    let mut kept = vec![];
    for range in regions {
        if keep_touched && range.touches(selection) {
            if let Some(mut content) = blocks.content(range) {
                content.iter_mut().for_each(set_source);
                edits.push((range.from, range.to, content));
            }
            kept.push(range);
        } else if let Some((replacement, removed)) = collapse_region(&blocks, range) {
            edits.push((range.from, range.to, replacement));
            deleted.extend(removed);
        }
    }
    splice_inline_all(&mut next, &edits);
    // The length deleted before each range of `deleted`.
    let before: Vec<usize> = std::iter::once(0)
        .chain(deleted.iter().scan(0, |sum, range| {
            *sum += range.to - range.from;
            Some(*sum)
        }))
        .collect();
    let map = |pos: usize| {
        let first = deleted.partition_point(|range| range.to <= pos);
        pos - before[first]
            - deleted
                .get(first)
                .map_or(0, |range| pos.saturating_sub(range.from))
    };
    Rewrite {
        document: next,
        selection: Selection {
            anchor: map(selection.anchor),
            head: map(selection.head),
        },
        revealed: kept
            .into_iter()
            .map(|range| Range {
                from: map(range.from),
                to: map(range.to),
            })
            .collect(),
    }
}

pub struct CollapsedSource {
    pub rewrite: Rewrite,
    pub stored_marks: Option<Vec<Value>>,
}

pub fn collapse_shown(
    document: &Value,
    selection: Selection,
    stored_marks: Option<&[Value]>,
) -> CollapsedSource {
    let at_end = selection.collapsed() && {
        let sources = source_regions(document);
        !sources.is_empty() && {
            let blocks = Blocks::new(document);
            sources
                .iter()
                .any(|region| blocks.adjacent_delimiters(*region).to == selection.head)
        }
    };
    let mut effective = stored_marks.map(<[Value]>::to_vec);
    if at_end {
        let inferred = textblocks(document)
            .into_iter()
            .find_map(|(start, block)| {
                let mut pos = start;
                children(&block).iter().find_map(|node| {
                    let end = pos + node_size(node);
                    let contains = selection.head > pos && selection.head <= end;
                    pos = end;
                    contains.then(|| node["marks"].as_array().cloned().unwrap_or_default())
                })
            })
            .unwrap_or_default();
        let marks = effective.get_or_insert(inferred);
        marks.retain(|mark| mark["type"] != SOURCE_MARK);
    }
    CollapsedSource {
        rewrite: collapse(document, selection, false),
        stored_marks: effective,
    }
}

pub fn normalize(
    document: &Value,
    selection: Selection,
    typed: bool,
    takes_before: bool,
) -> Rewrite {
    let collapsed = collapse(document, selection, true);
    let mut next = reveal(
        &collapsed.document,
        collapsed.selection,
        typed,
        takes_before,
    );
    next.revealed = source_regions(&next.document);
    next
}

#[derive(Debug, Clone, PartialEq)]
struct Snapshot {
    document: Value,
    selection: Selection,
}

/// History stores collapsed trees, so caret-only source rewrites cannot invalidate redo steps.
pub struct SourceEditor {
    view: Rewrite,
    history: crate::thread_views::undo::History<Snapshot>,
}
impl SourceEditor {
    pub fn new(document: Value, selection: Selection) -> Self {
        Self {
            view: normalize(&document, selection, false, true),
            history: Default::default(),
        }
    }
    pub fn view(&self) -> &Rewrite {
        &self.view
    }
    pub fn select(&mut self, selection: Selection, takes_before: bool) {
        self.view = normalize(&self.view.document, selection, false, takes_before);
    }
    pub fn apply(
        &mut self,
        document: Value,
        selection: Selection,
        transaction: crate::thread_views::undo::Transaction<'_>,
        now_ms: u64,
        takes_before: bool,
    ) {
        let before = collapse(&self.view.document, self.view.selection, false);
        self.history.record(
            &Snapshot {
                document: before.document,
                selection: before.selection,
            },
            transaction,
            now_ms,
        );
        self.view = if transaction.composition {
            Rewrite {
                revealed: source_regions(&document),
                document,
                selection,
            }
        } else {
            normalize(&document, selection, transaction.changed, takes_before)
        };
    }
    pub fn finish_composition(&mut self, takes_before: bool) {
        self.view = normalize(&self.view.document, self.view.selection, true, takes_before);
    }
    fn canonical(&self) -> Snapshot {
        let collapsed = collapse(&self.view.document, self.view.selection, false);
        Snapshot {
            document: collapsed.document,
            selection: collapsed.selection,
        }
    }
    pub fn undo(&mut self) -> bool {
        let Some(snapshot) = self.history.undo(&self.canonical()) else {
            return false;
        };
        self.view = normalize(&snapshot.document, snapshot.selection, false, true);
        true
    }
    pub fn redo(&mut self) -> bool {
        let Some(snapshot) = self.history.redo(&self.canonical()) else {
            return false;
        };
        self.view = normalize(&snapshot.document, snapshot.selection, false, true);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread_views::{
        composer::editor::{BuildOptions, build_document},
        rich_text::Mark,
    };
    fn build(source: &str) -> Value {
        build_document(
            source,
            BuildOptions::default(),
            |name| Some((name.into(), None)),
            |_, _| true,
        )
    }
    #[test]
    fn reveal_collapse_keeps_markdown_atoms_and_unicode_positions() {
        for source in [
            "**hello** tail",
            "*😀 hello* end",
            "~~**nested**~~ after",
            "**@src/main.rs** rest",
            "**a** and *b*",
        ] {
            let document = build(source);
            let shown = reveal(&document, Selection::caret(2), false, true);
            assert!(!shown.revealed.is_empty(), "{source}");
            assert_eq!(serialize_document(&shown.document).value, source);
            let collapsed = collapse(&shown.document, shown.selection, false);
            assert_eq!(serialize_document(&collapsed.document).value, source);
            assert!(source_regions(&collapsed.document).is_empty());
            assert_eq!(collapsed.selection, Selection::caret(2));
        }
    }
    #[test]
    fn arriving_and_typing_carets_choose_opposite_marker_sides() {
        let document = build("**word**");
        assert_eq!(
            reveal(&document, Selection::caret(1), false, false)
                .selection
                .head,
            1
        );
        assert_eq!(
            reveal(&document, Selection::caret(1), true, false)
                .selection
                .head,
            3
        );
        assert_eq!(
            reveal(&document, Selection::caret(5), false, true)
                .selection
                .head,
            9
        );
        assert_eq!(
            reveal(&document, Selection::caret(5), true, true)
                .selection
                .head,
            7
        );
    }
    #[test]
    fn leaving_source_parses_edits_and_adjacent_retyped_markers() {
        let document = json!({"type":"doc","content":[{"type":"paragraph","content":[source_text("**word"),{"type":"text","text":"** tail"}]}]});
        let result = normalize(&document, Selection::caret(13), false, true);
        assert_eq!(serialize_document(&result.document).value, "**word** tail");
        assert_eq!(
            marks(&children(&children(&result.document)[0])[0]),
            vec![Mark::Bold]
        );
        assert!(source_regions(&result.document).is_empty());
        assert_eq!(result.selection.head, 9);
    }
    #[test]
    fn non_faithful_delimiters_and_code_blocks_stay_styled() {
        let document = json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"\\"},{"type":"text","text":"word","marks":[{"type":"bold"}]}]}]});
        assert!(
            reveal(&document, Selection::caret(3), false, true)
                .revealed
                .is_empty()
        );
        let code = build("```\n**word**\n```");
        assert!(
            reveal(&code, Selection::caret(4), false, true)
                .revealed
                .is_empty()
        );
    }
    #[test]
    fn repeated_selection_normalization_is_stable_and_backward_ranges_survive() {
        let document = build("**word** tail");
        let selection = Selection { anchor: 4, head: 2 };
        let shown = normalize(&document, selection, false, true);
        let again = normalize(&shown.document, shown.selection, false, true);
        assert_eq!(shown, again);
        let restored = collapse(&shown.document, shown.selection, false);
        assert_eq!(restored.selection, selection);
    }
    #[test]
    fn source_navigation_after_undo_preserves_redo_and_atom_payloads() {
        use crate::thread_views::undo::{Replace, Transaction};
        let document = build("**one @file** tail");
        let mut editor = SourceEditor::new(document, Selection::caret(2));
        let mut changed = editor.view().document.clone();
        assert!(super::super::editor::splice_inline(
            &mut changed,
            4,
            4,
            &[source_text("new ")]
        ));
        editor.apply(
            changed,
            Selection::caret(8),
            Transaction {
                changed: true,
                steps: &[Some(Replace {
                    deleted: 0,
                    inserted: 4,
                })],
                ..Default::default()
            },
            0,
            true,
        );
        let written = serialize_document(&editor.view().document).value;
        assert!(written.contains("new "));
        assert!(editor.undo());
        assert_eq!(
            serialize_document(&editor.view().document).value,
            "**one @file** tail"
        );
        let end = node_size(&editor.view().document) - 1;
        editor.select(Selection::caret(end), true);
        assert!(editor.redo());
        assert_eq!(serialize_document(&editor.view().document).value, written);
        assert!(
            serialize_document(&editor.view().document)
                .runs
                .iter()
                .any(|run| run.node_name.as_deref() == Some("composer-mention"))
        );
        assert!(!editor.redo());
    }
    #[test]
    fn composition_defers_source_rewrites_until_commit() {
        use crate::thread_views::undo::Transaction;
        let mut editor = SourceEditor::new(build("text"), Selection::caret(2));
        let composed = build("**word**");
        editor.apply(
            composed.clone(),
            Selection::caret(3),
            Transaction {
                changed: true,
                composition: true,
                ..Default::default()
            },
            0,
            true,
        );
        assert_eq!(editor.view().document, composed);
        editor.finish_composition(true);
        assert!(!editor.view().revealed.is_empty());
        assert!(editor.undo());
        assert_eq!(serialize_document(&editor.view().document).value, "text");
    }
}
