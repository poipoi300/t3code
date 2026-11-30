//! Context records that travel with a paste: `composerContextClipboard.ts`'s HTML decoder and
//! `composerInlineTokenPaste.ts`'s `readPastedComposerContext` / `importPastedComposerText`.
//!
//! The clipboard's plain text is what the composer inserts. Its HTML can carry one bounded
//! `data-t3-context-fragment` attribute with the records the text refers to. Both come from one
//! paste event, so this module takes them together and keeps nothing between pastes.
//!
//! The HTML is untrusted: any page can set that attribute. The scan below is linear and makes no
//! tree, the decoded fragment is bounded before it is parsed, and only the records the pasted
//! text itself refers to, each by its own kind, are kept: a record no chip shows must never
//! travel with the message.

use std::collections::{BTreeMap, BTreeSet};

use t3_contracts::{
    chat_attachment::PROVIDER_SEND_TURN_MAX_ATTACHMENTS, composer_context::ComposerContextRecord,
    composer_context_clipboard::ComposerContextClipboardFragment,
};

use crate::{
    thread_views::{composer::context_records::rewrite_references, user_message::sanitize_label},
    types::{EnvironmentId, ThreadKey},
    view_logic::{
        context_references::collect_references,
        session::{
            markdown_link_presentation::thread_link_candidates, thread_links::replace_thread_links,
        },
    },
};

/// `MAX_FRAGMENT_CHARS`: the fragment's JSON, in UTF-16 code units.
pub const MAX_FRAGMENT_CHARS: usize = 16_000_000;
/// Percent encoding can expand each UTF-16 code unit to nine characters.
const ENCODED_FRAGMENT_MAX_CHARS: usize = MAX_FRAGMENT_CHARS * 9;
/// Room for the wrapper element around the attribute.
const HTML_WRAPPER_SLACK_CHARS: usize = 4096;
const ATTRIBUTE: &str = "data-t3-context-fragment";

// The TypeScript schema bounds neither of the next three, and an import allocates by them. The
// values are far past what a person draws or what an environment names a thread.
/// Regions, and separately strokes, of one pasted annotation.
pub const PASTED_ANNOTATION_MARKS_MAX: u64 = 1_000;
/// Regions and strokes of all the annotations of one paste.
pub const PASTED_MARKS_MAX: u64 = 4_000;
/// An environment, thread or item id, in UTF-16 code units.
const PASTED_ID_MAX_CHARS: usize = 4_096;
/// How deep the fragment's JSON may nest. The deepest record the contract describes takes six
/// levels, counting the fragment and its records array.
const FRAGMENT_MAX_DEPTH: usize = 16;
/// What the fragment's JSON may cost: an object 4, an array 2, a further member 1, about what
/// each takes to build. Two hundred full records stay under it.
const FRAGMENT_MAX_COST: usize = 1_000_000;

/// Why a fragment was not used. The text it came with is still pasted, as text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FragmentRefusal {
    /// The HTML, the attribute, the decoded JSON, its depth or cost, or a count or length in a
    /// record is past its limit.
    TooLarge,
    /// A bad percent escape, bytes that are not UTF-8, JSON that does not parse, a record count
    /// past `COMPOSER_CONTEXT_MAX_RECORDS`, a shape the contract does not accept, two records
    /// under one context id, or a pull request whose URL is not HTTPS.
    Malformed,
}

/// Whether `value` is past `limit` UTF-16 code units, counting no more than it must.
fn exceeds_utf16(value: &str, limit: usize) -> bool {
    value.len() > limit.saturating_mul(3)
        || (value.len() > limit && value.encode_utf16().nth(limit).is_some())
}

/// Elements whose content is not markup, so the attribute's text inside them is text.
fn raw_text_element(name: &[u8]) -> bool {
    [
        &b"script"[..],
        b"style",
        b"textarea",
        b"title",
        b"xmp",
        b"iframe",
        b"noembed",
        b"noframes",
        b"plaintext",
    ]
    .iter()
    .any(|raw| name.eq_ignore_ascii_case(raw))
}

fn skip_to(bytes: &[u8], from: usize, byte: u8) -> Option<usize> {
    bytes[from..]
        .iter()
        .position(|candidate| *candidate == byte)
        .map(|offset| from + offset)
}

/// The end of a raw text element's content: the next `</name` that closes it.
fn raw_text_end(bytes: &[u8], mut from: usize, name: &[u8]) -> Option<usize> {
    while let Some(open) = skip_to(bytes, from, b'<') {
        let tail = &bytes[open + 1..];
        if tail.first() == Some(&b'/')
            && tail[1..].len() >= name.len()
            && tail[1..1 + name.len()].eq_ignore_ascii_case(name)
            && tail
                .get(1 + name.len())
                .is_none_or(|next| next.is_ascii_whitespace() || matches!(next, b'/' | b'>'))
        {
            return Some(open);
        }
        from = open + 1;
    }
    None
}

/// The first `data-t3-context-fragment="…"` (or single-quoted) attribute that sits on a start
/// tag, left as written. One pass over the bytes, no backtracking: each byte is read a bounded
/// number of times. Comments, end tags, doctypes, raw text elements and other attributes' values
/// are skipped, so the attribute's text in the content of ordinary HTML does not count.
fn fragment_attribute(html: &str) -> Option<&str> {
    let bytes = html.as_bytes();
    let mut at = 0;
    while let Some(open) = skip_to(bytes, at, b'<') {
        at = open + 1;
        match bytes.get(at) {
            Some(b'!') if bytes[at..].starts_with(b"!--") => {
                // `<!-->` and `<!--->` are whole comments, so the search starts inside the opener.
                let from = open + 2;
                let end = bytes[from..]
                    .windows(3)
                    .position(|window| window == b"-->")?;
                at = from + end + 3;
            }
            Some(b'!' | b'?' | b'/') => at = skip_to(bytes, at, b'>')? + 1,
            Some(first) if first.is_ascii_alphabetic() => {
                let name_end = at
                    + bytes[at..]
                        .iter()
                        .position(|byte| byte.is_ascii_whitespace() || matches!(byte, b'/' | b'>'))
                        .unwrap_or(bytes.len() - at);
                let name = &bytes[at..name_end];
                at = name_end;
                let mut found = None;
                loop {
                    while bytes
                        .get(at)
                        .is_some_and(|byte| byte.is_ascii_whitespace() || *byte == b'/')
                    {
                        at += 1;
                    }
                    match bytes.get(at) {
                        None => return None,
                        Some(b'>') => {
                            at += 1;
                            break;
                        }
                        Some(_) => {}
                    }
                    // A name starting with `=` is part of the name, as in the HTML tokenizer.
                    let start = at;
                    at += 1;
                    while bytes.get(at).is_some_and(|byte| {
                        !byte.is_ascii_whitespace() && !matches!(byte, b'/' | b'>' | b'=')
                    }) {
                        at += 1;
                    }
                    let attribute = &bytes[start..at];
                    while bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
                        at += 1;
                    }
                    if bytes.get(at) != Some(&b'=') {
                        continue;
                    }
                    at += 1;
                    while bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
                        at += 1;
                    }
                    let value = match bytes.get(at) {
                        Some(&quote @ (b'"' | b'\'')) => {
                            let end = skip_to(bytes, at + 1, quote)?;
                            let value = at + 1..end;
                            at = end + 1;
                            Some(value)
                        }
                        _ => {
                            while bytes
                                .get(at)
                                .is_some_and(|byte| !byte.is_ascii_whitespace() && *byte != b'>')
                            {
                                at += 1;
                            }
                            None
                        }
                    };
                    // The first attribute of a name is the one a parser keeps.
                    if found.is_none() && attribute.eq_ignore_ascii_case(ATTRIBUTE.as_bytes()) {
                        found = Some(value);
                    }
                }
                if let Some(value) = found {
                    return value
                        .filter(|value| !value.is_empty())
                        .map(|value| &html[value]);
                }
                if raw_text_element(name) {
                    at = raw_text_end(bytes, at, name)?;
                }
            }
            _ => {}
        }
    }
    None
}

/// `decodeURIComponent` over bytes: `%XX` pairs only, and the result must be UTF-8. Stops as soon
/// as the output could not fit in `max_units` UTF-16 code units, which takes at least a third of
/// that in bytes.
fn percent_decode(encoded: &str, max_units: usize) -> Result<String, FragmentRefusal> {
    let bytes = encoded.as_bytes();
    let cap = max_units.saturating_mul(3);
    let digit = |byte: u8| char::from(byte).to_digit(16);
    let mut decoded = Vec::with_capacity(bytes.len().min(cap));
    let mut at = 0;
    while at < bytes.len() {
        if decoded.len() >= cap {
            return Err(FragmentRefusal::TooLarge);
        }
        if bytes[at] == b'%' {
            let pair = bytes.get(at + 1).zip(bytes.get(at + 2));
            let Some((high, low)) =
                pair.and_then(|(high, low)| Some((digit(*high)?, digit(*low)?)))
            else {
                return Err(FragmentRefusal::Malformed);
            };
            decoded.push((high * 16 + low) as u8);
            at += 3;
        } else {
            decoded.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8(decoded).map_err(|_| FragmentRefusal::Malformed)
}

/// Whether `json` nests past `FRAGMENT_MAX_DEPTH` or costs more than `FRAGMENT_MAX_COST`, in
/// one pass over the bytes outside its strings.
fn too_complex(json: &str) -> bool {
    let mut bytes = json.bytes();
    let (mut depth, mut cost) = (0_usize, 0_usize);
    while let Some(byte) = bytes.next() {
        match byte {
            b'"' => {
                while let Some(byte) = bytes.next() {
                    match byte {
                        b'\\' => {
                            bytes.next();
                        }
                        b'"' => break,
                        _ => {}
                    }
                }
                continue;
            }
            b'{' => {
                depth += 1;
                cost += 4;
            }
            b'[' => {
                depth += 1;
                cost += 2;
            }
            b',' => cost += 1,
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => continue,
        }
        if depth > FRAGMENT_MAX_DEPTH || cost > FRAGMENT_MAX_COST {
            return true;
        }
    }
    false
}

/// An `https://host` URL written as one: the parser alone also takes `https:host`, backslashes
/// and surrounding whitespace.
fn https_url(url: &str) -> bool {
    url.get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
        && !url[8..].starts_with('/')
        && !url
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
        && url::Url::parse(url).is_ok_and(|url| url.has_host())
}

/// The limits a pasted record must be within before anything is built from it.
fn check_records(records: &[ComposerContextRecord]) -> Result<(), FragmentRefusal> {
    let id = |value: &str| !exceeds_utf16(value, PASTED_ID_MAX_CHARS);
    let mut marks = 0_u64;
    for record in records {
        if !record.within_contract_limits() {
            return Err(FragmentRefusal::TooLarge);
        }
        let ids_fit = match record {
            ComposerContextRecord::PreviewAnnotation(annotation) => {
                for count in [annotation.region_count, annotation.stroke_count] {
                    let count = count.unwrap_or(0);
                    if count > PASTED_ANNOTATION_MARKS_MAX {
                        return Err(FragmentRefusal::TooLarge);
                    }
                    marks += count;
                }
                true
            }
            ComposerContextRecord::Thread(thread) => {
                id(&thread.environment_id.0) && id(&thread.thread_id.0)
            }
            ComposerContextRecord::Environment(environment) => id(&environment.environment_id.0),
            ComposerContextRecord::Response(response) => {
                id(&response.item_id.0)
                    && response
                        .subagents
                        .iter()
                        .flatten()
                        .flatten()
                        .all(|subagent| {
                            id(&subagent.thread_id.0)
                                && subagent
                                    .environment_id
                                    .iter()
                                    .flatten()
                                    .all(|environment| id(&environment.0))
                        })
            }
            ComposerContextRecord::ReviewComment(comment) => {
                if let Some(pull_request) = &comment.pull_request
                    && !https_url(&pull_request.url)
                {
                    return Err(FragmentRefusal::Malformed);
                }
                true
            }
            _ => true,
        };
        if !ids_fit || marks > PASTED_MARKS_MAX {
            return Err(FragmentRefusal::TooLarge);
        }
    }
    Ok(())
}

/// `decodeComposerContextClipboardHtml`: `Ok(None)` when the HTML names no fragment, an error when
/// it names one that cannot be used.
pub fn fragment_from_html(
    html: &str,
) -> Result<Option<ComposerContextClipboardFragment>, FragmentRefusal> {
    if html.is_empty() {
        return Ok(None);
    }
    if exceeds_utf16(html, ENCODED_FRAGMENT_MAX_CHARS + HTML_WRAPPER_SLACK_CHARS) {
        return Err(FragmentRefusal::TooLarge);
    }
    let Some(encoded) = fragment_attribute(html) else {
        return Ok(None);
    };
    if exceeds_utf16(encoded, ENCODED_FRAGMENT_MAX_CHARS) {
        return Err(FragmentRefusal::TooLarge);
    }
    // The decoded JSON is bounded again, after decoding and before any parsing.
    let json = percent_decode(encoded, MAX_FRAGMENT_CHARS)?;
    if exceeds_utf16(&json, MAX_FRAGMENT_CHARS) || too_complex(&json) {
        return Err(FragmentRefusal::TooLarge);
    }
    let fragment: ComposerContextClipboardFragment =
        serde_json::from_str(&json).map_err(|_| FragmentRefusal::Malformed)?;
    let source = &fragment.source;
    if [
        Some(source.environment_id.0.as_str()),
        source
            .thread_id
            .as_ref()
            .and_then(Option::as_ref)
            .map(|id| id.0.as_str()),
        source
            .message_id
            .as_ref()
            .and_then(Option::as_ref)
            .map(|id| id.0.as_str()),
    ]
    .into_iter()
    .flatten()
    .any(|id| exceeds_utf16(id, PASTED_ID_MAX_CHARS))
    {
        return Err(FragmentRefusal::TooLarge);
    }
    check_records(&fragment.records)?;
    // A second record under one id could stand in for the one a reference was resolved against.
    let mut ids = BTreeSet::new();
    if !fragment
        .records
        .iter()
        .all(|record| ids.insert(record.context_id()))
    {
        return Err(FragmentRefusal::Malformed);
    }
    Ok(Some(fragment))
}

/// The records a paste brings and how its text is rewritten once they are in the draft.
#[derive(Clone, Debug)]
pub struct PastedContext {
    /// The environment the fragment was copied in.
    pub source_environment: String,
    /// Only the records the text refers to, and the screenshots they depend on.
    pub records: Vec<ComposerContextRecord>,
    message_environment: EnvironmentId,
}

fn reference(record: &t3_contracts::composer_context::ThreadContextRecord, id: &str) -> String {
    format!(
        "[{}](t3-context://v1/thread/{id})",
        sanitize_label(&record.label.to_string(), "thread")
    )
}

/// The copied thread records, by the environment and thread each one names.
type CopiedThreads<'a> =
    BTreeMap<(&'a str, &'a str), &'a t3_contracts::composer_context::ThreadContextRecord>;

fn copied_threads(records: &[ComposerContextRecord]) -> CopiedThreads<'_> {
    let mut threads = CopiedThreads::new();
    for record in records {
        if let ComposerContextRecord::Thread(thread) = record {
            threads
                .entry((&thread.environment_id.0, &thread.thread_id.0))
                .or_insert(thread);
        }
    }
    threads
}

/// The copied record a pasted thread link names, from this environment or the one it names.
fn linked_record<'a>(
    threads: &CopiedThreads<'a>,
    link: &crate::view_logic::session::markdown_link_presentation::ThreadLink,
    message_environment: &EnvironmentId,
) -> Option<&'a t3_contracts::composer_context::ThreadContextRecord> {
    // A v1 link names no machine, so it stays a link.
    link.environment.as_ref()?;
    let candidates: Vec<ThreadKey> = thread_link_candidates(link, message_environment);
    candidates.iter().find_map(|key| {
        threads
            .get(&(key.environment.0.as_str(), key.thread.0.as_str()))
            .copied()
    })
}

/// `readPastedComposerContext`: what a paste of `text` with `html` imports into a draft of
/// `message_environment`, or `None` to paste the text alone: no usable fragment, no record the
/// text refers to, or more attachments than a message may carry.
pub fn plan_paste(
    text: &str,
    html: &str,
    message_environment: &EnvironmentId,
) -> Option<PastedContext> {
    let fragment = fragment_from_html(html).ok().flatten()?;
    // Pasted thread links count as references too: a copied thread is its link.
    let threads = copied_threads(&fragment.records);
    let with_chips = replace_thread_links(text, |link, _| {
        let record = linked_record(&threads, link, message_environment)?;
        Some(reference(record, &record.context_id.0))
    });
    // `fragment_from_html` refused repeated ids, so each id names one record.
    let by_id: BTreeMap<&str, usize> = fragment
        .records
        .iter()
        .enumerate()
        .map(|(index, record)| (record.context_id().0.as_str(), index))
        .collect();
    // A reference brings a record of its own kind; an element chip also names an annotation.
    let referenced: BTreeSet<usize> = collect_references(&with_chips)
        .into_iter()
        .filter_map(|reference| {
            let index = *by_id.get(reference.context_id)?;
            let kind = fragment.records[index].kind();
            (kind == reference.kind
                || (reference.kind == "element" && kind == "preview-annotation"))
                .then_some(index)
        })
        .collect();
    // An annotation brings its screenshot, which the text does not name: an image, and nothing
    // that image or any other record names in turn.
    let screenshots: Vec<usize> = referenced
        .iter()
        .filter_map(|index| match &fragment.records[*index] {
            ComposerContextRecord::PreviewAnnotation(annotation) => {
                let screenshot = annotation.screenshot_context_id.as_ref()?;
                by_id.get(screenshot.0.as_str()).copied()
            }
            _ => None,
        })
        .filter(|index| matches!(fragment.records[*index], ComposerContextRecord::Image(_)))
        .collect();
    let mut wanted = referenced;
    wanted.extend(screenshots);
    let records: Vec<ComposerContextRecord> = fragment
        .records
        .into_iter()
        .enumerate()
        .filter_map(|(index, record)| wanted.contains(&index).then_some(record))
        .collect();
    let attachments = records
        .iter()
        .filter(|record| {
            matches!(
                record,
                ComposerContextRecord::Image(_) | ComposerContextRecord::File(_)
            )
        })
        .count();
    if records.is_empty() || attachments > PROVIDER_SEND_TURN_MAX_ATTACHMENTS {
        return None;
    }
    Some(PastedContext {
        source_environment: fragment.source.environment_id.0,
        records,
        message_environment: message_environment.clone(),
    })
}

impl PastedContext {
    /// `importPastedComposerText`'s second half: `rewritten` maps the ids the import changed, and
    /// a copied thread's link becomes its chip only when the import took the record.
    pub fn rewrite(&self, text: &str, rewritten: &BTreeMap<String, String>) -> String {
        let text = rewrite_references(text, rewritten);
        let threads = copied_threads(&self.records);
        replace_thread_links(&text, |link, _| {
            let record = linked_record(&threads, link, &self.message_environment)?;
            let id = rewritten.get(&record.context_id.0)?;
            Some(reference(record, id))
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use t3_contracts::composer_context::COMPOSER_CONTEXT_MAX_RECORDS;

    use super::*;
    use crate::persistence::encode_uri_component;

    const LINK: &str = "https://app.t3.codes/threads/env/thread-b";

    fn environment() -> EnvironmentId {
        EnvironmentId("env".into())
    }

    fn thread(id: &str) -> Value {
        json!({"version":1,"kind":"thread","contextId":format!("thread_{id}"),"label":"Parser",
            "environmentId":"env","threadId":id,"title":"Parser"})
    }

    fn fragment(records: Vec<Value>) -> String {
        json!({"version":1,"source":{"environmentId":"env"},"records":records}).to_string()
    }

    fn attribute(fragment: &str) -> String {
        format!(
            "data-t3-context-fragment=\"{}\"",
            encode_uri_component(fragment)
        )
    }

    fn ids(records: &[ComposerContextRecord]) -> Vec<&str> {
        records
            .iter()
            .map(|record| record.context_id().0.as_str())
            .collect()
    }

    fn found(html: &str) -> bool {
        matches!(fragment_from_html(html), Ok(Some(_)))
    }

    #[test]
    fn the_attribute_is_read_from_a_start_tag_in_either_quote_style() {
        let json = fragment(vec![thread("thread-b")]);
        let attribute = attribute(&json);
        let encoded = encode_uri_component(&json);
        for html in [
            crate::navigation::palette_service::clipboard_html(LINK, &json),
            format!("<meta charset='utf-8'><div {attribute}><p>text</p></div>"),
            format!(
                "<html>\r\n<body>\r\n<!--StartFragment--><span class=\"a>b\" {attribute}>x</span>"
            ),
            format!("<DIV hidden DATA-T3-CONTEXT-FRAGMENT='{encoded}'/>"),
            format!("<!doctype html><!--><div id=x data-t3-context-fragment = \"{encoded}\">"),
            format!("<style>a{{}}</style><script>1<2</script><div {attribute}>"),
        ] {
            assert!(found(&html), "{html}");
        }
    }

    #[test]
    fn the_attributes_text_anywhere_else_is_not_a_fragment() {
        let json = fragment(vec![thread("thread-b")]);
        let attribute = attribute(&json);
        let encoded = encode_uri_component(&json);
        for html in [
            attribute.clone(),
            format!("<p>{attribute}</p>"),
            format!("<p>1 < 2 {attribute}</p>"),
            format!("&lt;div {attribute}&gt;"),
            format!("<!-- <div {attribute}> -->"),
            format!("<!-- unterminated <div {attribute}>"),
            format!("<!bogus <div {attribute}"),
            format!("</div {attribute}>"),
            format!("<script>'<div {attribute}>'</script>"),
            format!("<textarea><div {attribute}></textarea>"),
            format!("<title><div {attribute}>"),
            format!("<a title='{attribute}'>x</a>"),
            format!("<a title=\"<div data-t3-context-fragment='{encoded}'>\">x</a>"),
            // Unquoted, empty, unterminated, or not the first attribute of the name.
            format!("<div data-t3-context-fragment={encoded}>"),
            format!("<div data-t3-context-fragment=\"\" {attribute}>"),
            format!("<div data-t3-context-fragment=\"{encoded}"),
            format!("<div {attribute}"),
            format!("<div data-t3-context-fragment-extra=\"{encoded}\">"),
        ] {
            assert_eq!(fragment_from_html(&html), Ok(None), "{html}");
        }
    }

    #[test]
    fn long_hostile_markup_is_scanned_once() {
        // A scan that restarted from each opener would not finish on these.
        for unit in [
            "<",
            "<a ",
            "<a b=c ",
            "<!",
            "</",
            "<!---->",
            "<script></scripx",
            "<a x='>",
        ] {
            let html = unit.repeat(2_000_000 / unit.len());
            assert_eq!(fragment_from_html(&html), Ok(None), "{unit}");
        }
        let scripts = "<script></script>".repeat(100_000);
        assert_eq!(fragment_from_html(&scripts), Ok(None));
    }

    #[test]
    fn a_fragment_that_cannot_be_used_says_why() {
        let html = |value: &str| format!("<div data-t3-context-fragment=\"{value}\">");
        let json = fragment(vec![thread("thread-b")]);
        let encoded = encode_uri_component(&json);
        for bad in [
            format!("%ZZ{encoded}"),
            format!("%+1{encoded}"),
            format!("{encoded}%"),
            format!("{encoded}%4"),
            format!("%FF{encoded}"),
            // A lone surrogate, which decodeURIComponent refuses.
            format!("%ED%A0%80{encoded}"),
            encode_uri_component(&json[..json.len() - 1]),
            encode_uri_component(
                &json.replace("\"version\":1,\"source\"", "\"version\":2,\"source\""),
            ),
            encode_uri_component("[]"),
        ] {
            assert_eq!(
                fragment_from_html(&html(&bad)),
                Err(FragmentRefusal::Malformed),
                "{}",
                &bad[..12.min(bad.len())]
            );
        }
        let records =
            |count: usize| fragment((0..count).map(|index| thread(&index.to_string())).collect());
        assert!(found(&html(&encode_uri_component(&records(
            COMPOSER_CONTEXT_MAX_RECORDS
        )))));
        assert_eq!(
            fragment_from_html(&html(&encode_uri_component(&records(
                COMPOSER_CONTEXT_MAX_RECORDS + 1
            )))),
            Err(FragmentRefusal::Malformed)
        );
    }

    #[test]
    fn the_limit_applies_to_the_decoded_json() {
        let padded = |units: usize| {
            let base = r#"{"version":1,"source":{"environmentId":"env"},"records":[],"pad":""}"#;
            base.replace(
                "\"pad\":\"\"",
                &format!("\"pad\":\"{}\"", "x".repeat(units - base.len())),
            )
        };
        let html = |json: &str| {
            format!(
                "<div data-t3-context-fragment=\"{}\">",
                encode_uri_component(json)
            )
        };
        assert!(found(&html(&padded(MAX_FRAGMENT_CHARS))));
        assert_eq!(
            fragment_from_html(&html(&padded(MAX_FRAGMENT_CHARS + 1))),
            Err(FragmentRefusal::TooLarge)
        );
        // Past three bytes a unit the decoder stops without finishing.
        let endless = format!(
            "<div data-t3-context-fragment=\"{}\">",
            "a".repeat(MAX_FRAGMENT_CHARS * 3 + 2)
        );
        assert_eq!(fragment_from_html(&endless), Err(FragmentRefusal::TooLarge));
        // The limit counts UTF-16 units, not bytes.
        assert!(!exceeds_utf16(&"é".repeat(10), 10));
        assert!(exceeds_utf16(&"é".repeat(11), 10));
        assert!(exceeds_utf16(&"😀".repeat(6), 10));
    }

    fn annotation(id: &str, screenshot: Option<&str>) -> Value {
        let mut record = json!({"version":1,"kind":"preview-annotation","contextId":id,
            "label":"Note","annotationId":"a1","pageUrl":"https://x.test","pageTitle":null,
            "comment":"c","targetSummary":"t","styleChanges":[]});
        if let Some(screenshot) = screenshot {
            record["screenshotContextId"] = json!(screenshot);
        }
        record
    }

    fn image(id: &str) -> Value {
        json!({"version":1,"kind":"image","contextId":id,"label":"shot","attachmentId":id,
            "name":"shot.png","mimeType":"image/png","sizeBytes":1})
    }

    fn html_of(records: Vec<Value>) -> String {
        format!("<div {}>", attribute(&fragment(records)))
    }

    #[test]
    fn only_referenced_records_and_their_screenshots_are_kept() {
        let html = html_of(vec![
            image("image_shot"),
            annotation("preview-annotation_a1", Some("image_shot")),
            image("image_other"),
            thread("thread-b"),
            thread("thread-c"),
        ]);
        let text =
            format!("[Note](t3-context://v1/preview-annotation/preview-annotation_a1) {LINK}");
        let pasted = plan_paste(&text, &html, &environment()).expect("records");
        assert_eq!(
            ids(&pasted.records),
            ["image_shot", "preview-annotation_a1", "thread_thread-b"]
        );
        // A text that refers to none of them imports nothing.
        assert!(plan_paste("plain words", &html, &environment()).is_none());
    }

    #[test]
    fn two_records_under_one_id_refuse_the_fragment() {
        let mut renamed = thread("thread-b");
        renamed["title"] = json!("Renamed");
        for second in [thread("thread-b"), renamed, image("thread_thread-b")] {
            assert_eq!(
                refusal(vec![thread("thread-b"), second]),
                Some(FragmentRefusal::Malformed)
            );
        }
    }

    #[test]
    fn more_attachments_than_a_message_carries_are_refused_whole() {
        let plan = |count: usize| {
            let records: Vec<Value> = (0..count).map(|i| image(&format!("image_{i}"))).collect();
            let text: String = (0..count)
                .map(|i| format!("![s](t3-context://v1/image/image_{i}) "))
                .collect();
            plan_paste(&text, &html_of(records), &environment())
        };
        assert!(plan(PROVIDER_SEND_TURN_MAX_ATTACHMENTS).is_some());
        assert!(plan(PROVIDER_SEND_TURN_MAX_ATTACHMENTS + 1).is_none());
    }

    #[test]
    fn a_copied_threads_link_becomes_its_chip_only_when_the_import_took_it() {
        let html = html_of(vec![thread("thread-b")]);
        let text = format!(
            "see {LINK} and `{LINK}` and https://app.t3.codes/threads/env/other\n[old](t3-context://v1/terminal/terminal_1)"
        );
        let pasted = plan_paste(&text, &html, &environment()).expect("records");
        let none = BTreeMap::new();
        assert_eq!(pasted.rewrite(&text, &none), text, "refused: as written");
        let taken = BTreeMap::from([("thread_thread-b".to_owned(), "thread_thread-b".to_owned())]);
        assert_eq!(
            pasted.rewrite(&text, &taken),
            text.replacen(LINK, "[Parser](t3-context://v1/thread/thread_thread-b)", 1)
        );
    }

    /// The error of a fragment holding `records`, or `None` when it is usable.
    fn refusal(records: Vec<Value>) -> Option<FragmentRefusal> {
        fragment_from_html(&html_of(records)).err()
    }

    fn with(mut record: Value, field: &str, value: Value) -> Value {
        record[field] = value;
        record
    }

    fn review(url: Option<&str>) -> Value {
        let mut record = json!({"version":1,"kind":"review-comment","contextId":"review-comment_r",
            "label":"Review","sectionId":"s","sectionTitle":"t","filePath":"f","startIndex":0,
            "endIndex":0,"rangeLabel":"Line 1","text":"fix","diff":""});
        if let Some(url) = url {
            record["pullRequest"] = json!({"number":1,"title":"t","url":url,"headBranch":"h",
                "baseBranch":"b","state":"open","isDraft":false});
        }
        record
    }

    #[test]
    fn counts_and_lengths_past_the_contracts_refuse_the_whole_fragment() {
        let long = |units: usize| json!("x".repeat(units));
        let many = |count: usize, item: Value| Value::Array(vec![item; count]);
        let note = || annotation("preview-annotation_a1", None);
        let terminal = || {
            json!({"version":1,"kind":"terminal","contextId":"terminal_t","label":"T",
                "terminalId":"t","terminalLabel":"T","lineStart":1,"lineEnd":1,"text":"x"})
        };
        let element = |styles: usize| {
            json!({"pageUrl":"u","pageTitle":null,"tagName":"a","selector":null,"htmlPreview":"",
                "componentName":null,"source":null,"styles":"x".repeat(styles)})
        };
        let change = |value: usize| {
            json!({"targetId":"t","selector":null,"property":"p","previousValue":"",
                "value":"x".repeat(value)})
        };
        let pasted_record = |record: Value| refusal(vec![thread("thread-b"), record]);
        for (name, at_limit, past) in [
            (
                "label",
                with(note(), "label", long(200)),
                with(note(), "label", long(201)),
            ),
            (
                "comment",
                with(note(), "comment", long(8_000)),
                with(note(), "comment", long(8_001)),
            ),
            (
                "pageUrl",
                with(note(), "pageUrl", long(2_048)),
                with(note(), "pageUrl", long(2_049)),
            ),
            (
                "annotationId",
                with(note(), "annotationId", long(2_048)),
                with(note(), "annotationId", long(2_049)),
            ),
            (
                "styleChanges",
                with(note(), "styleChanges", many(200, json!("a: b → c"))),
                with(note(), "styleChanges", many(201, json!("a: b → c"))),
            ),
            (
                "elements",
                with(note(), "elements", many(50, element(1))),
                with(note(), "elements", many(51, element(1))),
            ),
            (
                "element styles",
                with(note(), "elements", many(1, element(8_000))),
                with(note(), "elements", many(1, element(8_001))),
            ),
            (
                "elementIds",
                with(note(), "elementIds", many(50, json!("e"))),
                with(note(), "elementIds", many(51, json!("e"))),
            ),
            (
                "styleChangeDetails",
                with(note(), "styleChangeDetails", many(200, change(1))),
                with(note(), "styleChangeDetails", many(201, change(1))),
            ),
            (
                "style value",
                with(note(), "styleChangeDetails", many(1, change(8_000))),
                with(note(), "styleChangeDetails", many(1, change(8_001))),
            ),
            (
                "regionCount",
                with(note(), "regionCount", json!(1_000)),
                with(note(), "regionCount", json!(1_001)),
            ),
            (
                "strokeCount",
                with(note(), "strokeCount", json!(1_000)),
                with(note(), "strokeCount", json!(2_000_000_u64)),
            ),
            (
                "terminal text",
                with(terminal(), "text", long(64_000)),
                with(terminal(), "text", long(64_001)),
            ),
            (
                "line number",
                with(terminal(), "lineEnd", json!(9_007_199_254_740_991_u64)),
                with(terminal(), "lineEnd", json!(9_007_199_254_740_992_u64)),
            ),
            (
                "review diff",
                with(review(None), "diff", long(32_000)),
                with(review(None), "diff", long(32_001)),
            ),
            (
                "thread id",
                with(thread("thread-c"), "threadId", long(4_096)),
                with(thread("thread-c"), "threadId", long(4_097)),
            ),
            (
                "attachment id",
                with(image("image_i"), "attachmentId", long(128)),
                with(image("image_i"), "attachmentId", long(129)),
            ),
        ] {
            assert_eq!(pasted_record(at_limit), None, "{name} at its limit");
            assert_eq!(
                pasted_record(past),
                Some(FragmentRefusal::TooLarge),
                "{name} past its limit"
            );
        }
    }

    #[test]
    fn the_marks_of_one_paste_are_bounded_together() {
        let annotations = |count: usize| {
            (0..count)
                .map(|index| {
                    let mut record = annotation(&format!("preview-annotation_{index}"), None);
                    record["regionCount"] = json!(500);
                    record["strokeCount"] = json!(500);
                    record
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(refusal(annotations(4)), None);
        assert_eq!(refusal(annotations(5)), Some(FragmentRefusal::TooLarge));
    }

    #[test]
    fn a_fragment_of_too_many_values_is_refused_before_it_is_built() {
        let nested = |count: usize| {
            vec![with(
                thread("thread-b"),
                "junk",
                Value::Array(vec![json!(0); count]),
            )]
        };
        assert_eq!(refusal(nested(900_000)), None);
        assert_eq!(refusal(nested(1_100_000)), Some(FragmentRefusal::TooLarge));
        // An object costs more than a member of a list.
        let objects = |count: usize| {
            let junk = Value::Array(vec![json!({}); count]);
            vec![with(thread("thread-b"), "junk", junk)]
        };
        assert_eq!(refusal(objects(190_000)), None);
        assert_eq!(refusal(objects(210_000)), Some(FragmentRefusal::TooLarge));
        // Punctuation inside strings is not structure.
        let words = with(thread("thread-b"), "junk", json!("[{,\\\"".repeat(200_000)));
        assert_eq!(refusal(vec![words]), None);
    }

    #[test]
    fn nesting_past_the_depth_limit_refuses_the_fragment() {
        // The fragment, its records array and the record are three of the levels.
        let nested = |levels: usize| {
            let junk = (0..levels).fold(json!(0), |inner, _| json!({"a":inner}));
            vec![with(thread("thread-b"), "junk", junk)]
        };
        assert_eq!(refusal(nested(13)), None);
        assert_eq!(refusal(nested(14)), Some(FragmentRefusal::TooLarge));
        // Brackets inside strings do not nest.
        let words = with(thread("thread-b"), "junk", json!("[{".repeat(100)));
        assert_eq!(refusal(vec![words]), None);
    }

    #[test]
    fn the_source_ids_and_pull_request_number_are_bounded() {
        let html = |field: &str, units: usize| {
            let mut json: Value = serde_json::from_str(&fragment(vec![])).expect("fragment");
            json["source"][field] = json!("x".repeat(units));
            format!("<div {}>", attribute(&json.to_string()))
        };
        for field in ["environmentId", "threadId", "messageId"] {
            assert!(found(&html(field, 4_096)), "{field}");
            assert_eq!(
                fragment_from_html(&html(field, 4_097)),
                Err(FragmentRefusal::TooLarge),
                "{field}"
            );
        }
        let mut numbered = review(Some("https://host.test/pr/1"));
        numbered["pullRequest"]["number"] = json!(0);
        assert_eq!(refusal(vec![numbered]), Some(FragmentRefusal::TooLarge));
    }

    #[test]
    fn a_pull_request_opens_over_https_only() {
        assert_eq!(refusal(vec![review(Some("https://host.test/pr/1"))]), None);
        for url in [
            "file:///etc/passwd",
            "http://host.test/pr/1",
            "javascript:alert(1)",
            "host.test/pr/1",
            "",
            "https://",
            "https:foo",
            "https:/host.test/pr/1",
            "https:///host.test/pr/1",
            "https:\\\\host.test\\pr",
            " https://host.test/pr/1",
            "https://host.test/pr/1 ",
            "https://host.test/pr 1",
            "https://host.test/\npr",
        ] {
            assert_eq!(
                refusal(vec![review(Some(url))]),
                Some(FragmentRefusal::Malformed),
                "{url}"
            );
        }
    }

    #[test]
    fn the_decoder_stops_at_its_cap_without_growing_past_it() {
        assert_eq!(percent_decode("aaa", 1).as_deref(), Ok("aaa"));
        assert_eq!(percent_decode("aaaa", 1), Err(FragmentRefusal::TooLarge));
    }
}
