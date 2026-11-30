//! The inline-reference operations used when snapshotting a composer send.
use crate::{thread_views::text_scan::Next, view_logic::JsTrim};

pub use t3_shared::composer_context_references::{ContextReference, is_context_id};

/// The references of `text`: the same ones the server expands, from the shared reader.
pub fn collect_references(text: &str) -> Vec<ContextReference<'_>> {
    t3_shared::composer_context_references::references(text).collect()
}

pub fn strip_references(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut cursor = 0;
    for reference in collect_references(text) {
        result.push_str(&text[cursor..reference.start]);
        cursor = reference.end;
    }
    result.push_str(&text[cursor..]);
    result
}

pub fn provider_text_for_display(text: &str) -> String {
    let mut result = String::new();
    let mut cursor = 0;
    let mut scan = 0;
    // The last `[` before a marker, looked for once past each stretch of the text.
    let mut open = None;
    let mut looked = 0;
    let mut closes = Next::default();
    while let Some(relative) = text[scan..].find("; ref=") {
        let marker = scan + relative;
        scan = marker + 6;
        if let Some(found) = text[looked..marker].rfind('[') {
            open = Some(looked + found);
        }
        looked = marker;
        let Some(start) = open.filter(|start| *start >= cursor) else {
            continue;
        };
        let Some(end) = text[marker..].find(']').map(|n| marker + n + 1) else {
            break;
        };
        let label = &text[start + 1..marker];
        let prefix = "\n\n<t3_context version=\"1\">\n<context kind=\"";
        let Some(tail) = text[end..].strip_prefix(prefix) else {
            result.push_str(&text[cursor..end]);
            cursor = end;
            continue;
        };
        let id = &text[marker + 6..end - 1];
        let valid_label = label.chars().next().is_some_and(|c| c.is_ascii_uppercase())
            && label.contains(": ")
            && !label.contains(['[', ']', ';', '\n']);
        let Some(kind_end) = tail
            .find('"')
            .filter(|n| tail[n + 1..].starts_with(&format!(" id=\"{id}\"")))
        else {
            result.push_str(&text[cursor..end]);
            cursor = end;
            continue;
        };
        let close = "</t3_context>";
        let from = end + prefix.len() + kind_end;
        let Some(close_at) = closes
            .at(from, || text[from..].find(close).map(|at| from + at))
            .filter(|_| valid_label)
        else {
            result.push_str(&text[cursor..end]);
            cursor = end;
            continue;
        };
        result.push_str(&text[cursor..start]);
        result.push('[');
        result.push_str(label);
        result.push(']');
        cursor = close_at + close.len();
        scan = cursor;
        looked = looked.max(cursor.min(text.len()));
    }
    result.push_str(&text[cursor..]);
    result
}

pub(crate) fn escape_provider_context_payload(text: &str) -> String {
    let mut result = String::new();
    let mut cursor = 0;
    for (index, _) in text.match_indices('<') {
        let tail = text[index + 1..]
            .strip_prefix('/')
            .unwrap_or(&text[index + 1..]);
        let matched = ["t3_context", "context"].iter().any(|tag| {
            tail.get(..tag.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(tag))
                && tail[tag.len()..]
                    .chars()
                    .next()
                    .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
        });
        if matched {
            result.push_str(&text[cursor..index]);
            result.push_str("&lt;");
            cursor = index + 1;
        }
    }
    result.push_str(&text[cursor..]);
    result
}

pub fn remove_reference(text: &str, context_id: &str) -> String {
    // From the last reference back, as the web does, collecting what stays behind each one: a
    // removal in place would move the rest of the text once per reference.
    let mut kept: Vec<&str> = Vec::new();
    let mut cursor = text.len();
    for reference in collect_references(text)
        .into_iter()
        .rev()
        .filter(|r| r.context_id == context_id)
    {
        let mut start = reference.start;
        let mut between = &text[reference.end..cursor];
        let after = between
            .bytes()
            .next()
            .or_else(|| kept.last().and_then(|piece| piece.bytes().next()));
        if after == Some(b' ') {
            if !between.is_empty() {
                between = &between[1..];
            } else if let Some(piece) = kept.pop()
                && piece.len() > 1
            {
                kept.push(&piece[1..]);
            }
        } else if start > 0 && text.as_bytes()[start - 1] == b' ' {
            start -= 1;
        }
        if !between.is_empty() {
            kept.push(between);
        }
        cursor = start;
    }
    let mut result = text[..cursor].to_owned();
    result.extend(kept.into_iter().rev());
    if cursor >= result.len() {
        result.js_trim_end().to_owned()
    } else {
        result
    }
}

pub fn kind_scoped_id(kind: &str, producer_id: &str) -> String {
    let id = format!("{kind}_{producer_id}");
    if is_context_id(&id) {
        return id;
    }
    let units: Vec<_> = id.encode_utf16().collect();
    let mut forward = 0x811c9dc5_u32;
    let mut reverse = 0x9dc5811c_u32;
    for (a, b) in units.iter().zip(units.iter().rev()) {
        forward = (forward ^ u32::from(*a)).wrapping_mul(0x01000193);
        reverse = (reverse ^ u32::from(*b)).wrapping_mul(0x01000193);
    }
    let mut slug = String::new();
    let mut separator = false;
    for ch in id.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            if separator && !slug.is_empty() {
                slug.push('-');
            }
            separator = false;
            slug.push(ch);
        } else {
            separator = true;
        }
    }
    let slug: String = slug.trim_matches('-').chars().take(48).collect();
    format!(
        "{}-{forward:08x}{reverse:08x}",
        if slug.is_empty() { "ctx" } else { &slug }
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn references_keep_surrounding_whitespace_and_ignore_invalid_links() {
        assert_eq!(
            strip_references("yoo [Terminal 1](t3-context://v1/terminal/ctx-expired) waddup"),
            "yoo  waddup"
        );
        assert_eq!(strip_references("![x](t3-context://v1/image/id)"), "");
        for text in [
            "[x](t3-context://v2/terminal/id)",
            "[x](t3-context://v1/Terminal/id)",
            "[x](t3-context://v1/terminal/id/path)",
        ] {
            assert_eq!(strip_references(text), text);
        }
    }

    #[test]
    fn nested_open_brackets_follow_the_source_regex() {
        assert_eq!(
            strip_references("prefix [outer[inner](t3-context://v1/terminal/a) suffix"),
            "prefix  suffix"
        );
    }

    #[test]
    fn removal_handles_repeated_references_and_boundary_spaces() {
        assert_eq!(
            remove_reference(
                "[x](t3-context://v1/terminal/a) hello [x](t3-context://v1/terminal/a) ",
                "a"
            ),
            "hello "
        );
        assert_eq!(
            remove_reference("hello [x](t3-context://v1/terminal/a) world", "a"),
            "hello world"
        );
        assert_eq!(remove_reference("hello", "a"), "hello");
        // Each removal sees the text the later ones left, so a space can go for each.
        let a = "[x](t3-context://v1/terminal/a)";
        let b = "[y](t3-context://v1/terminal/b)";
        assert_eq!(remove_reference(&format!("l {a} {a} r"), "a"), "l r");
        assert_eq!(
            remove_reference(&format!("l{a}{a}  r {b}"), "a"),
            format!("lr {b}")
        );
        assert_eq!(
            remove_reference(&format!("{a} {a}{b} {a} "), "a"),
            format!("{b} ")
        );
        assert_eq!(kind_scoped_id("terminal", "ctx-1"), "terminal_ctx-1");
    }
}
