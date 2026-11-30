use super::markdown_link_presentation::{
    ThreadLink, parse_thread_link_href, thread_link_candidates,
};
use crate::thread_views::text_scan::Next;
use crate::types::{EnvironmentId, ThreadKey};

const HOSTED: &str = "https://app.t3.codes/threads/";

/// The longest destination read as a thread link: two ids, each far under this.
const MAX_THREAD_LINK: usize = 8 * 1024;

/// Where each delimiter of a link destination was last found: many openers may share one far
/// delimiter, or have none.
#[derive(Default)]
struct Destinations {
    labeled: Next,
    angle: Next,
    close: Next,
    space: Next,
    quotes: [Next; 2],
}
impl Destinations {
    /// `(<href>)` at `at`: its length and the href.
    fn labeled<'a>(&mut self, markdown: &'a str, at: usize) -> Option<(usize, &'a str)> {
        markdown[at..].strip_prefix("(<")?;
        let start = at + 2;
        // An href with whitespace is no thread link, so the search stops there.
        let end = self
            .labeled
            .char(markdown, start, |c| c == '>' || c.is_whitespace())?;
        markdown[end..]
            .starts_with(">)")
            .then(|| (end + 2 - at, &markdown[start..end]))
    }

    /// `(href)` at `at`, the href holding no whitespace: its length and the href.
    fn plain<'a>(&mut self, markdown: &'a str, at: usize) -> Option<(usize, &'a str)> {
        markdown[at..].strip_prefix('(')?;
        let start = at + 1;
        let close = self.close.char(markdown, start, |c| c == ')')?;
        let spaced = self
            .space
            .char(markdown, start, char::is_whitespace)
            .is_some_and(|space| space < close);
        (!spaced).then(|| (close + 1 - at, &markdown[start..close]))
    }

    /// The length of any other destination at `at`, which no thread link is read inside.
    fn unrelated(&mut self, markdown: &str, at: usize) -> Option<usize> {
        let tail = markdown[at..].strip_prefix('(')?;
        let base = at + 1;
        let mut end = 0;
        if tail.starts_with('<') {
            let close = self
                .angle
                .char(markdown, base + 1, |c| matches!(c, '>' | '\n' | '<'))?;
            if markdown.as_bytes()[close] != b'>' {
                return None;
            }
            end = close + 1 - base;
        } else {
            let mut nested = false;
            for (i, ch) in tail.char_indices() {
                match ch {
                    '(' if nested => return None,
                    '(' => nested = true,
                    ')' if nested => nested = false,
                    ')' => return Some(i + 2),
                    c if c.is_whitespace() => {
                        if nested {
                            return None;
                        }
                        end = i;
                        break;
                    }
                    _ => {}
                }
                end = i + ch.len_utf8();
            }
            if nested {
                return None;
            }
        }
        let href_end = end;
        while tail
            .as_bytes()
            .get(end)
            .is_some_and(|c| matches!(c, b' ' | b'\t'))
        {
            end += 1;
        }
        if end > href_end
            && let Some(&quote) = tail
                .as_bytes()
                .get(end)
                .filter(|c| matches!(c, b'\'' | b'"'))
        {
            let quote = char::from(quote);
            let close =
                self.quotes[usize::from(quote == '"')]
                    .char(markdown, base + end + 1, |c| c == quote || c == '\n')?;
            if markdown.as_bytes()[close] == b'\n' {
                return None;
            }
            end = close + 1 - base;
        }
        tail[end..].starts_with(')').then_some(end + 2)
    }
}

fn hosted_end(source: &str) -> Option<usize> {
    let tail = source.strip_prefix(HOSTED)?;
    let segment = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'%' | b'-');
    let env = tail.bytes().take_while(|c| segment(*c)).count();
    let tail = tail.get(env..)?.strip_prefix('/')?;
    let thread = tail.bytes().take_while(|c| segment(*c)).count();
    (env > 0 && thread > 0).then_some(HOSTED.len() + env + 1 + thread)
}

pub fn replace_thread_links(
    markdown: &str,
    mut replace: impl FnMut(&ThreadLink, Option<&str>) -> Option<String>,
) -> String {
    let mut result = String::new();
    let mut destinations = Destinations::default();
    let parse = |href: &str| {
        (href.len() <= MAX_THREAD_LINK)
            .then(|| parse_thread_link_href(href))
            .flatten()
    };
    let mut at = 0;
    let mut copied = 0;
    while at < markdown.len() {
        let source = &markdown[at..];
        let Some(ch) = source.chars().next() else {
            break;
        };
        if ch == '\\'
            && source
                .as_bytes()
                .get(1)
                .is_some_and(u8::is_ascii_punctuation)
        {
            at += 2;
            continue;
        }
        if matches!(ch, '`' | '~') {
            let run = source.bytes().take_while(|b| *b == ch as u8).count();
            if run >= 3 {
                at += source[run..]
                    .find(&source[..run])
                    .map_or(source.len(), |i| i + 2 * run);
                continue;
            }
            if ch == '`'
                && let Some(close) = source[run..].find(&source[..run])
                && !source[run..run + close].contains('\n')
            {
                at += close + 2 * run;
                continue;
            }
        }
        let mut matched = None;
        let mut skip = None;
        if ch == '[' {
            let label_end = source[1..].find(['[', ']', '\n']).map(|i| i + 1);
            if let Some(end) = label_end.filter(|end| source.as_bytes()[*end] == b']') {
                let destination = at + end + 1;
                let thread = destinations
                    .labeled(markdown, destination)
                    .or_else(|| destinations.plain(markdown, destination));
                if let Some((length, href)) = thread
                    && let Some(link) = parse(href)
                {
                    matched = Some((end + 1 + length, link, Some(&source[1..end])));
                } else {
                    skip = destinations
                        .unrelated(markdown, destination)
                        .map(|length| end + 1 + length);
                }
            }
        } else if ch == '<' {
            // The next `<`, `>` or whitespace: only `>` closes an autolink.
            let end = source[1..]
                .find(|c: char| matches!(c, '<' | '>') || c.is_whitespace())
                .map(|i| i + 1)
                .filter(|end| source.as_bytes()[*end] == b'>');
            if let Some(end) = end
                && let Some(link) = parse(&source[1..end])
            {
                matched = Some((end + 1, link, None));
            }
        }
        if matched.is_none() && skip.is_none() && source.starts_with(HOSTED) {
            let url_char = |c: char| c.is_ascii_alphanumeric() || "%/?#=&@+-".contains(c);
            if !markdown[..at].chars().next_back().is_some_and(url_char)
                && let Some(end) = hosted_end(source)
                && !source[end..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || "_%/?#-".contains(c))
                && let Some(link) = parse(&source[..end])
            {
                matched = Some((end, link, None));
            }
        }
        if let Some((length, link, label)) = matched {
            if let Some(replacement) = replace(&link, label) {
                result.push_str(&markdown[copied..at]);
                result.push_str(&replacement);
                copied = at + length;
            }
            at += length;
        } else {
            at += skip.unwrap_or(ch.len_utf8());
        }
    }
    result.push_str(&markdown[copied..]);
    result
}

pub fn thread_link_refs(markdown: &str, environment: &EnvironmentId) -> Vec<ThreadKey> {
    let mut refs = Vec::new();
    replace_thread_links(markdown, |link, _| {
        for key in thread_link_candidates(link, environment) {
            if !refs.contains(&key) {
                refs.push(key);
            }
        }
        None
    });
    refs
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn upstream_links_inside_other_links_and_escapes_stay_written() {
        let hosted = "https://app.t3.codes/threads/there/t1";
        let labeled = "[There](t3-thread://v2/there/t1)";
        let cases = vec![
            (format!("https://example.com/?next={hosted}"), None),
            (
                format!("[Example](https://example.com/?next={hosted})"),
                None,
            ),
            (format!("[ {hosted} ](https://example.com)"), None),
            (
                format!("[{hosted}](<https://example.com/a b> \"Title\")"),
                None,
            ),
            (
                format!("[a](https://example.com/x_(y)) {hosted}"),
                Some(format!("[a](https://example.com/x_(y)) {labeled}")),
            ),
            (
                format!("({hosted}) **{hosted}**"),
                Some(format!("({labeled}) **{labeled}**")),
            ),
            (
                format!("[[[ [old]({hosted})"),
                Some(format!("[[[ {labeled}")),
            ),
            (format!(r"\\[old]({hosted})"), Some(format!(r"\\{labeled}"))),
            (
                format!(r"\\\\[old]({hosted})"),
                Some(format!(r"\\\\{labeled}")),
            ),
            (
                format!(r"\[old]({hosted})"),
                Some(format!(r"\[old]({labeled})")),
            ),
            (
                format!(r"\[ {hosted} ](https://example.com)"),
                Some(format!(r"\[ {labeled} ](https://example.com)")),
            ),
            (
                r"\[old](t3-thread://v2/there/t1) \<t3-thread://v2/there/t1>".into(),
                None,
            ),
        ];
        for (markdown, expected) in cases {
            let actual = replace_thread_links(&markdown, |_, _| Some(labeled.into()));
            assert_eq!(
                actual,
                expected.as_deref().unwrap_or(&markdown),
                "{markdown}"
            );
            let refs = thread_link_refs(&markdown, &EnvironmentId("local".into()));
            assert_eq!(refs.len(), usize::from(expected.is_some()), "{markdown}");
        }
        for literal in [
            format!("`{hosted}`"),
            format!("```\n{hosted}\n```"),
            format!("~~~\n{hosted}\n~~~"),
            format!("{hosted}/longer"),
        ] {
            assert!(thread_link_refs(&literal, &EnvironmentId("local".into())).is_empty());
        }
    }
    #[test]
    fn labeled_internal_links_angle_autolinks_and_hosted_urls_are_found() {
        for markdown in [
            "[title](t3-thread://v1/a)",
            "[title](<t3-thread://v2/env/a(b)>)",
            "<t3-thread://v1/a>",
            "https://app.t3.codes/threads/env/a",
        ] {
            let mut count = 0;
            assert_eq!(
                replace_thread_links(markdown, |link, _| {
                    assert!(
                        parse_thread_link_href(if link.environment.is_none() {
                            "t3-thread://v1/a"
                        } else {
                            "t3-thread://v2/env/a"
                        })
                        .is_some()
                    );
                    count += 1;
                    Some("REPLACED".into())
                }),
                "REPLACED"
            );
            assert_eq!(count, 1);
        }
    }
}
