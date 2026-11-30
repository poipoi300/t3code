//! What the line parser must not read: formulas, citations, context references and mentions that
//! span lines. Each is found on the whole source, once, and stands in it as one marker, as
//! `buildTiptapContent` does.
use super::{
    Atom, AtomKind, AtomRange, BlockKind, Document, collect_inline_atoms, link_atoms, math_ranges,
    overlaps,
};
use crate::thread_views::text_scan::Utf16Offsets;
use crate::view_logic::context_references::{ContextReference, collect_references};
use std::collections::HashSet;

#[derive(Debug)]
pub(crate) struct Mask {
    /// Bytes of the source.
    pub start: usize,
    pub end: usize,
    /// The atom the editor shows for it. A formula is plain source.
    pub atom: Option<Atom>,
}

#[derive(Debug)]
pub(crate) struct Masked {
    /// A character the source does not hold, from those that are no text, spacing or syntax.
    pub marker: char,
    /// The source with `marker` for each mask.
    pub text: String,
    /// In order and apart; the nth stands where the nth marker does.
    pub masks: Vec<Mask>,
}

/// U+FFFC, as the web uses, or a private use character. None when `text` holds all of them.
pub(crate) fn unused_marker(text: &str) -> Option<char> {
    if !text.contains('\u{fffc}') {
        return Some('\u{fffc}');
    }
    let used: HashSet<char> = text.chars().filter(|ch| *ch >= '\u{e000}').collect();
    ('\u{e000}'..='\u{f8ff}')
        .chain('\u{f0000}'..='\u{ffffd}')
        .chain('\u{100000}'..='\u{10fffd}')
        .find(|candidate| !used.contains(candidate))
}

/// None only when no character is left to mask with: such a text is shown as it is written.
pub(crate) fn mask(source: &str) -> Option<Masked> {
    let marker = unused_marker(source)?;
    let formulas = math_ranges(source);
    let offsets = Utf16Offsets::new(source);
    let mut atoms = link_atoms(source);
    // Only a quoted mention holds a newline.
    if source.contains("@\"") {
        let spanning: Vec<_> = collect_inline_atoms(source, &atoms)
            .into_iter()
            .filter(|atom| atom.kind == AtomKind::Mention && atom.source.contains('\n'))
            .filter(|atom| !overlaps(&atoms, atom.range))
            .collect();
        atoms.extend(spanning);
        atoms.sort_by_key(|atom| atom.range.start);
    }
    let mut masks: Vec<_> = formulas
        .iter()
        .map(|&(start, end)| Mask {
            start,
            end,
            atom: None,
        })
        .collect();
    for atom in atoms {
        let (Some(start), Some(end)) =
            (offsets.byte(atom.range.start), offsets.byte(atom.range.end))
        else {
            continue;
        };
        // One that shares any text with a formula is part of what the formula says.
        let after = formulas.partition_point(|formula| formula.1 <= start);
        if formulas.get(after).is_none_or(|formula| formula.0 >= end) {
            masks.push(Mask {
                start,
                end,
                atom: Some(atom),
            });
        }
    }
    masks.sort_by_key(|mask| mask.start);
    let mut text = String::new();
    let mut from = 0;
    for mask in &masks {
        text.push_str(&source[from..mask.start]);
        text.push(marker);
        from = mask.end;
    }
    text.push_str(&source[from..]);
    Some(Masked {
        marker,
        text,
        masks,
    })
}

impl Masked {
    /// The byte ranges of the source that a rich editor shows as code blocks, in order.
    fn code_ranges(&self, source: &str) -> Vec<(usize, usize)> {
        if !source.contains("```") && !source.contains("~~~") {
            return Vec::new();
        }
        let masked = Utf16Offsets::new(&self.text);
        // Where each marker is in the masked text, and how far the source has run ahead after it.
        let mut shifts = Vec::with_capacity(self.masks.len());
        let mut ahead = 0;
        for (at, mask) in self.text.match_indices(self.marker).zip(&self.masks) {
            ahead += (mask.end - mask.start) - at.1.len();
            shifts.push((at.0, ahead));
        }
        let to_source = |byte: usize| {
            let passed = shifts.partition_point(|(at, _)| *at < byte);
            byte + passed.checked_sub(1).map_or(0, |index| shifts[index].1)
        };
        Document::parse(self.text.as_str(), false)
            .blocks
            .iter()
            .filter(|block| matches!(block.kind, BlockKind::Code { .. }))
            .filter_map(|block| {
                Some((
                    to_source(masked.byte(block.start)?),
                    to_source(masked.byte(block.end)?),
                ))
            })
            .collect()
    }
}

/// The context references of `source` that a composer shows as chips: `styled` is its rich mode,
/// which shows code blocks as code. The rest are text.
pub fn shown_references(source: &str, styled: bool) -> Vec<ContextReference<'_>> {
    let mut references = collect_references(source);
    if references.is_empty() {
        return references;
    }
    let Some(masked) = mask(source) else {
        return Vec::new();
    };
    let code = if styled {
        masked.code_ranges(source)
    } else {
        Vec::new()
    };
    references.retain(|reference| {
        let index = masked
            .masks
            .partition_point(|mask| mask.start < reference.start);
        let chip = masked.masks.get(index).is_some_and(|mask| {
            mask.start == reference.start
                && mask
                    .atom
                    .as_ref()
                    .is_some_and(|atom| atom.kind == AtomKind::ContextReference)
        });
        let index = code.partition_point(|block| block.1 <= reference.start);
        chip && code
            .get(index)
            .is_none_or(|block| block.0 > reference.start)
    });
    references
}

/// The UTF-16 ranges of `source` that are plain source: formulas, and code blocks.
pub(super) fn hidden_ranges(source: &str) -> Vec<AtomRange> {
    let Some(masked) = mask(source) else {
        return Vec::new();
    };
    let mut ranges: Vec<_> = masked
        .masks
        .iter()
        .filter(|mask| mask.atom.is_none())
        .map(|mask| (mask.start, mask.end))
        .chain(masked.code_ranges(source))
        .collect();
    ranges.sort_unstable();
    let offsets = Utf16Offsets::new(source);
    let mut hidden: Vec<AtomRange> = Vec::new();
    for (start, end) in ranges {
        let range = AtomRange {
            start: offsets.units(start),
            end: offsets.units(end),
        };
        match hidden.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => hidden.push(range),
        }
    }
    hidden
}
