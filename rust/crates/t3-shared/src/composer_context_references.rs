//! The one reader of `t3-context://v1/` links, after
//! `packages/shared/src/composerContextReferences.ts`. What a client shows as chips, rewrites
//! and sends, and what the server expands for the provider, are all what this finds.
//!
//! The web's pattern is `(!?)\[([^\]\n]{0,512})\]\((t3-context:\/\/v1\/[^\s)]{1,200})\)`.

use t3_contracts::composer_context::COMPOSER_CONTEXT_LABEL_MAX_CHARS;

const OPEN: &str = "](t3-context://v1/";
const MAX_LABEL_UNITS: usize = 512;
const MAX_TARGET_UNITS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextReference<'a> {
    pub kind: &'a str,
    pub context_id: &'a str,
    /// As written between the brackets; see [`sanitize_label`].
    pub label: &'a str,
    /// Where the link is in the text, in bytes, with the `!` of an image.
    pub start: usize,
    pub end: usize,
}

/// `\s` of a JavaScript pattern.
pub fn is_js_space(ch: char) -> bool {
    matches!(ch, '\u{9}'..='\u{d}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}'
        | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

/// Every reference in `text`, in order, as `collectComposerContextReferences` finds them. Linear
/// in the text: neither a label nor a target is read past what the pattern takes.
pub fn references(text: &str) -> impl Iterator<Item = ContextReference<'_>> {
    // Where the last link the pattern took ends.
    let mut taken = 0;
    text.match_indices(OPEN).filter_map(move |(label_end, _)| {
        if label_end < taken {
            return None;
        }
        // The leftmost `[` close enough, with no `]` and no newline between.
        let mut open = None;
        let mut units = 0;
        for (offset, ch) in text[taken..label_end].char_indices().rev() {
            if matches!(ch, ']' | '\n') || units > MAX_LABEL_UNITS {
                break;
            }
            if ch == '[' {
                open = Some(taken + offset);
            }
            units += ch.len_utf16();
        }
        let open = open?;
        let target = &text[label_end + OPEN.len()..];
        let mut units = 0;
        let mut close = None;
        for (offset, ch) in target.char_indices() {
            if ch == ')' {
                close = Some(offset);
                break;
            }
            units += ch.len_utf16();
            if units > MAX_TARGET_UNITS || is_js_space(ch) {
                break;
            }
        }
        let close = close.filter(|close| *close > 0)?;
        // A link of the pattern's shape is taken whole, even when its kind or id is not one.
        taken = label_end + OPEN.len() + close + 1;
        let (kind, context_id) = parse_target(&target[..close])?;
        let image = open > 0 && text.as_bytes()[open - 1] == b'!';
        Some(ContextReference {
            kind,
            context_id,
            label: &text[open + 1..label_end],
            start: open - usize::from(image),
            end: taken,
        })
    })
}

/// `kind/id`, what follows `t3-context://v1/`.
fn parse_target(target: &str) -> Option<(&str, &str)> {
    let (kind, id) = target.split_once('/')?;
    (kind.len() <= 40
        && kind.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && kind
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && is_context_id(id))
    .then_some((kind, id))
}

pub fn is_context_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// `parseComposerContextHref`: the kind and context id a whole href names.
pub fn parse_href(href: &str) -> Option<(&str, &str)> {
    parse_target(href.strip_prefix("t3-context://v1/")?)
}

/// `sanitizeComposerContextLabel`.
pub fn sanitize_label(label: &str, kind: &str) -> String {
    let mut clean = String::new();
    for word in label
        .split(|ch| matches!(ch, '[' | ']' | '\\') || is_js_space(ch))
        .filter(|word| !word.is_empty())
    {
        if !clean.is_empty() {
            clean.push(' ');
        }
        clean.push_str(word);
        if clean.len() > 4 * COMPOSER_CONTEXT_LABEL_MAX_CHARS {
            break;
        }
    }
    let mut units = 0;
    let end = clean.char_indices().find_map(|(index, ch)| {
        units += ch.len_utf16();
        (units > COMPOSER_CONTEXT_LABEL_MAX_CHARS).then_some(index)
    });
    if let Some(end) = end {
        clean.truncate(end);
    }
    if clean.is_empty() { kind.into() } else { clean }
}
