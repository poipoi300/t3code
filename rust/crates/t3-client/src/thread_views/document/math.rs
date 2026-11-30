//! Where formulas sit in composer source, which no chip or style reads. Every search for a
//! closing delimiter goes through an index or a remembered position: an unmatched opener must not
//! make the scan quadratic.
use super::{Links, is_closing_fence, parse_opening_fence};
use crate::thread_views::text_scan::Runs;
use std::collections::BTreeMap;

pub(super) fn math_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges = vec![];
    let mut opened = false;
    let mut dollars = false;
    for (index, byte) in text.bytes().enumerate() {
        if matches!(byte, b'\n' | b'\r') {
            opened = false;
        } else if byte == b'$' {
            if opened && text.as_bytes().get(index.wrapping_sub(1)) != Some(&b' ') {
                dollars = true;
                break;
            }
            opened = true;
        }
    }
    let has_table = text
        .lines()
        .any(|line| line.contains('|') && line.contains("---"));
    let mut links = Links::default();
    let mut tails = None::<LinkTails>;
    let mut backticks = None::<Runs>;
    let mut closers = [[TexClose::default(); 2]; 2];
    let mut dollar_index = None::<DollarIndex>;
    let mut fences = None::<ClosingFences>;
    let mut at = 0;
    let mut checked = 0;
    let mut line_start = 0;
    // Where the current line first holds more than indentation and quote markers.
    let mut prefix_end = None::<(usize, usize)>;
    let mut indented_code = false;
    while at < text.len() {
        if let Some(relative) = text[checked..at].rfind('\n') {
            line_start = checked + relative + 1;
        }
        checked = at;
        if let Some((end, Some(_))) = links.at(text, at) {
            at = end;
            continue;
        }
        let tail = &text[at..];
        if at == line_start {
            let line = tail.split('\n').next().unwrap_or_default();
            let previous = text[..line_start]
                .strip_suffix('\n')
                .unwrap_or_default()
                .rsplit('\n')
                .next()
                .unwrap_or_default();
            let indented = tail.starts_with("    ") || tail.starts_with('\t');
            if (indented && (indented_code || line_start == 0 || previous.trim().is_empty()))
                || (indented_code && line.trim().is_empty())
            {
                indented_code = true;
                at += line.len() + usize::from(tail.as_bytes().get(line.len()) == Some(&b'\n'));
                continue;
            }
            indented_code = false;
        }
        if (tail.starts_with("```") || tail.starts_with("~~~"))
            && at
                <= match prefix_end {
                    Some((line, end)) if line == line_start => end,
                    _ => {
                        let end = text[line_start..]
                            .find(|ch| !matches!(ch, ' ' | '\t' | '>'))
                            .map_or(text.len(), |end| line_start + end);
                        prefix_end = Some((line_start, end));
                        end
                    }
                }
            && let Some(line_end) = tail.find('\n')
            && let Some(fence) = parse_opening_fence(tail[..line_end].trim_end_matches('\r'))
            && fence.language.split_whitespace().next() == Some("math")
        {
            let body = at + line_end + 1;
            if let Some(end) = fences
                .get_or_insert_with(|| ClosingFences::new(text))
                .after(body, &fence.fence)
            {
                ranges.push((at, end));
                at = end;
                continue;
            }
        }
        if (tail.starts_with("http://") || tail.starts_with("https://") || tail.starts_with("www."))
            && text[..at]
                .chars()
                .next_back()
                .is_none_or(|ch| !ch.is_alphanumeric())
        {
            at += tail
                .find(|ch: char| ch.is_whitespace() || matches!(ch, '<' | '>'))
                .unwrap_or(tail.len());
            continue;
        }
        if tail.starts_with("](")
            && let Some(end) = tails
                .get_or_insert_with(|| LinkTails::new(text))
                .closed(text, at + 1)
        {
            at = end;
            continue;
        }
        if tail.starts_with('`') {
            // The longest end of this run that a later run closes, as trying each length from
            // the whole run down would find it.
            let length = tail.bytes().take_while(|byte| *byte == b'`').count();
            let runs = backticks.get_or_insert_with(|| Runs::of(text, b'`'));
            let after = at + length;
            let closed = runs.longest_from(after, length);
            at = match runs.first_at_least(after, closed) {
                Some((start, _)) if closed > 0 => start + closed,
                _ => after,
            };
            continue;
        }
        let table_line = has_table && text[line_start..].starts_with('|');
        if tail.starts_with("\\(") || tail.starts_with("\\[") {
            let square = tail.starts_with("\\[");
            let closer = &mut closers[usize::from(square)][usize::from(table_line)];
            if let Some(end) = closer.end(text, at + 2, square, table_line) {
                ranges.push((at, end));
                at = end;
                continue;
            }
        } else if tail.starts_with('\\') {
            at += 1;
            if let Some(ch) = text[at..].chars().next()
                && ch.is_ascii_punctuation()
            {
                at += ch.len_utf8();
            }
            continue;
        } else if dollars && tail.starts_with('$') {
            let count = tail.bytes().take_while(|byte| *byte == b'$').count();
            let index = dollar_index.get_or_insert_with(|| DollarIndex::new(text));
            if let Some(end) = index.math_end(text, at, count, table_line) {
                ranges.push((at, end));
                at = end;
                continue;
            }
            at += count;
            continue;
        }
        at += tail.chars().next().map_or(1, char::len_utf8);
    }
    ranges
}

/// Where the tail of a markdown link ends, `](destination "title")`, for every `](` of a text.
/// The text is indexed once: each question is a few searches in it.
struct LinkTails {
    /// Every unescaped `(` with what closes it, in order.
    parens: Vec<(usize, Option<usize>)>,
    closes: Vec<usize>,
    /// Spaces and controls: none is part of a bare destination.
    stops: Vec<usize>,
    /// Runs of spacing, each with how many line endings it holds.
    spacing: Vec<(usize, usize, usize)>,
    /// The lines that hold nothing, by where the one before them ends.
    blanks: Vec<usize>,
    /// Unescaped `"`, `'`, `>`, `<` and line endings.
    double: Vec<usize>,
    single: Vec<usize>,
    angle_close: Vec<usize>,
    angle_breaks: Vec<usize>,
}
impl LinkTails {
    fn new(text: &str) -> Self {
        let bytes = text.as_bytes();
        let mut tails = Self {
            parens: Vec::new(),
            closes: Vec::new(),
            stops: Vec::new(),
            spacing: Vec::new(),
            blanks: Vec::new(),
            double: Vec::new(),
            single: Vec::new(),
            angle_close: Vec::new(),
            angle_breaks: Vec::new(),
        };
        let mut open = Vec::new();
        let mut escaped = false;
        // Where the last line ending was, while only spacing has followed it.
        let mut ended = None;
        for (at, &byte) in bytes.iter().enumerate() {
            let ending = byte == b'\n' || (byte == b'\r' && bytes.get(at + 1) != Some(&b'\n'));
            if matches!(byte, b' ' | b'\t' | b'\r' | b'\n') {
                match tails.spacing.last_mut() {
                    Some(run) if run.1 == at => {
                        run.1 += 1;
                        run.2 += usize::from(ending);
                    }
                    _ => tails.spacing.push((at, at + 1, usize::from(ending))),
                }
            } else {
                ended = None;
            }
            if ending {
                if let Some(before) = ended {
                    tails.blanks.push(before);
                }
                ended = Some(at);
                tails.angle_breaks.push(at);
            }
            if byte <= b' ' || byte == 0x7f {
                tails.stops.push(at);
            }
            if std::mem::take(&mut escaped) && byte.is_ascii_punctuation() {
                continue;
            }
            match byte {
                b'\\' => escaped = true,
                b'(' => {
                    open.push(tails.parens.len());
                    tails.parens.push((at, None));
                }
                b')' => {
                    tails.closes.push(at);
                    if let Some(index) = open.pop() {
                        tails.parens[index].1 = Some(at);
                    }
                }
                b'"' => tails.double.push(at),
                b'\'' => tails.single.push(at),
                b'>' => tails.angle_close.push(at),
                b'<' => tails.angle_breaks.push(at),
                _ => {}
            }
        }
        // A `<` is found after the line ending that follows it in the text.
        tails.angle_breaks.sort_unstable();
        tails
    }

    /// Past the spacing at `at`, unless a line there holds nothing.
    fn past_spacing(&self, at: usize) -> Option<usize> {
        match self.spacing.binary_search_by_key(&at, |run| run.0) {
            Ok(index) => {
                let (_, end, endings) = self.spacing[index];
                (endings < 2).then_some(end)
            }
            Err(_) => Some(at),
        }
    }

    /// Just past the `)` of the link tail that the `(` at `open` starts.
    fn closed(&self, text: &str, open: usize) -> Option<usize> {
        let next = |positions: &[usize], from: usize| {
            positions
                .get(positions.partition_point(|found| *found < from))
                .copied()
        };
        let bytes = text.as_bytes();
        let start = self.past_spacing(open + 1)?;
        let destination_end = match *bytes.get(start)? {
            b')' => return Some(start + 1),
            b'<' => {
                let end = next(&self.angle_close, start + 1)?;
                if next(&self.angle_breaks, start + 1).is_some_and(|found| found < end) {
                    return None;
                }
                end + 1
            }
            _ => {
                let index = self
                    .parens
                    .binary_search_by_key(&open, |pair| pair.0)
                    .ok()?;
                let stop = next(&self.stops, start).unwrap_or(text.len());
                // What closes the tail's `(` ends a destination that no spacing ends first.
                if let Some(close) = self.parens[index].1
                    && close < stop
                {
                    return Some(close + 1);
                }
                // Otherwise every `(` of the destination is closed within it.
                let opened = self.parens.partition_point(|pair| pair.0 < stop)
                    - self.parens.partition_point(|pair| pair.0 < start);
                let closed = self.closes.partition_point(|found| *found < stop)
                    - self.closes.partition_point(|found| *found < start);
                if opened != closed {
                    return None;
                }
                stop
            }
        };
        let mut at = self.past_spacing(destination_end)?;
        if at > destination_end
            && let Some(&marker) = bytes.get(at)
            && matches!(marker, b'"' | b'\'' | b'(')
        {
            let end = match marker {
                b'"' => next(&self.double, at + 1),
                b'\'' => next(&self.single, at + 1),
                _ => next(&self.closes, at + 1),
            }?;
            if next(&self.blanks, at + 1).is_some_and(|blank| blank < end) {
                return None;
            }
            at = self.past_spacing(end + 1)?;
        }
        (bytes.get(at) == Some(&b')')).then_some(at + 1)
    }
}

/// The last search for a `\)` or `\]`: it answers every opener from `from` to where it stopped.
#[derive(Clone, Copy, Default)]
struct TexClose {
    from: usize,
    stop: usize,
    closed: bool,
    substantive: Option<usize>,
}
impl TexClose {
    /// Just past the closer of the formula whose body starts at `start`.
    fn end(&mut self, text: &str, start: usize, square: bool, table_line: bool) -> Option<usize> {
        if !(self.from > 0 && self.from <= start && start <= self.stop) {
            *self = Self::scan(text, start, if square { "\\]" } else { "\\)" }, table_line);
        }
        // `\[` needs more in it than numbers and punctuation spacing.
        let substantive = !square || self.substantive.is_some_and(|at| at >= start);
        (self.closed && substantive).then_some(self.stop + 2)
    }

    fn scan(text: &str, from: usize, close: &str, table_line: bool) -> Self {
        let mut at = from;
        let mut substantive = None;
        let mut closed = false;
        while at < text.len() {
            let rest = &text[at..];
            let ch = rest.chars().next().unwrap_or_default();
            if ch == '`' || (table_line && matches!(ch, '\r' | '\n')) {
                break;
            }
            if rest.starts_with(close) {
                closed = true;
                break;
            }
            if rest.starts_with("\\\\") {
                at += 2;
                continue;
            }
            if ch != '\\'
                && ch != ' '
                && ch != ','
                && !matches!(ch, '\r' | '\n')
                && !ch.is_ascii_digit()
            {
                substantive = Some(at);
            }
            at += ch.len_utf8();
        }
        Self {
            from,
            stop: at,
            closed,
            substantive,
        }
    }
}

/// Where a `$` formula can end or has to give up.
struct DollarIndex {
    backticks: Vec<usize>,
    newlines: Vec<usize>,
    schemes: Vec<usize>,
    /// Runs of unescaped `$`: all of them, and the starts of those of each length.
    runs: Runs,
    exact: BTreeMap<usize, Vec<usize>>,
}
impl DollarIndex {
    fn new(text: &str) -> Self {
        let mut backticks = Vec::new();
        let mut newlines = Vec::new();
        let mut runs = Vec::new();
        let mut exact = BTreeMap::<usize, Vec<usize>>::new();
        let bytes = text.as_bytes();
        let mut slashes = 0;
        let mut at = 0;
        while at < bytes.len() {
            match bytes[at] {
                b'`' => backticks.push(at),
                b'\n' | b'\r' => newlines.push(at),
                b'$' => {
                    let length = bytes[at..].iter().take_while(|byte| **byte == b'$').count();
                    // An odd run of backslashes escapes the first `$`.
                    let escaped = slashes % 2;
                    if length > escaped {
                        runs.push((at + escaped, length - escaped));
                        exact
                            .entry(length - escaped)
                            .or_default()
                            .push(at + escaped);
                    }
                    slashes = 0;
                    at += length;
                    continue;
                }
                _ => {}
            }
            slashes = if bytes[at] == b'\\' { slashes + 1 } else { 0 };
            at += 1;
        }
        Self {
            backticks,
            newlines,
            schemes: text.match_indices("://").map(|(at, _)| at).collect(),
            runs: Runs::new(runs),
            exact,
        }
    }

    /// Just past the formula that the `open` dollars at `at` start.
    fn math_end(&self, text: &str, at: usize, open: usize, single_line: bool) -> Option<usize> {
        let body = at + open;
        let first = *text.as_bytes().get(body)?;
        let whitespace = matches!(first, b' ' | b'\t' | b',');
        let flow = open >= 2 && matches!(first, b'\n' | b'\r');
        if open == 1 && (whitespace || matches!(first, b'\n' | b'\r')) {
            return None;
        }
        let next = |positions: &[usize]| {
            positions
                .get(positions.partition_point(|found| *found < body))
                .copied()
                .unwrap_or(usize::MAX)
        };
        let mut stop = next(&self.backticks).min(next(&self.schemes));
        if !flow && (open == 1 || single_line) {
            stop = stop.min(next(&self.newlines));
        }
        let (cursor, count) = if flow {
            self.runs.first_at_least(body, open)?
        } else {
            let starts = self.exact.get(&open)?;
            (
                *starts.get(starts.partition_point(|start| *start < body))?,
                open,
            )
        };
        if cursor >= stop {
            return None;
        }
        let before = text[..cursor].chars().next_back()?;
        let after = text[cursor + count..].chars().next();
        if flow {
            return text[cursor + count..]
                .chars()
                .take_while(|ch| !matches!(ch, '\r' | '\n'))
                .all(char::is_whitespace)
                .then_some(cursor + count);
        }
        if matches!(before, '\r' | '\n') || after.is_some_and(|ch| ch.is_ascii_digit()) {
            return None;
        }
        if before == ','
            && !whitespace
            && after.is_some_and(|ch| {
                !ch.is_whitespace() && !matches!(ch, '.' | ',' | ';' | ':' | ')' | ']' | '}')
            })
        {
            return None;
        }
        let close_whitespace = matches!(before, ' ' | '\t') || (before == ',' && whitespace);
        (whitespace == close_whitespace).then_some(cursor + count)
    }
}

/// The lines that can close a ```` ```math ```` block, quoted or indented ones included.
struct ClosingFences {
    backticks: Runs,
    tildes: Runs,
    /// Where each such line's text ends, by the line's start.
    ends: BTreeMap<usize, usize>,
}
impl ClosingFences {
    fn new(text: &str) -> Self {
        let mut found = [Vec::new(), Vec::new()];
        let mut ends = BTreeMap::new();
        let mut start = 0;
        for line in text.split_inclusive('\n') {
            let content = line.trim_end_matches(['\r', '\n']);
            let marker = content.trim_start_matches([' ', '\t', '>']);
            for (kind, fence) in ["```", "~~~"].into_iter().enumerate() {
                if is_closing_fence(marker, fence) {
                    let length = marker
                        .bytes()
                        .take_while(|b| *b == fence.as_bytes()[0])
                        .count();
                    found[kind].push((start, length));
                    ends.insert(start, start + content.len());
                }
            }
            start += line.len();
        }
        let [backticks, tildes] = found.map(Runs::new);
        Self {
            backticks,
            tildes,
            ends,
        }
    }

    /// Where the first line from `body` that closes `fence` ends.
    fn after(&self, body: usize, fence: &str) -> Option<usize> {
        let runs = if fence.starts_with('`') {
            &self.backticks
        } else {
            &self.tildes
        };
        let (start, _) = runs.first_at_least(body, fence.len())?;
        self.ends.get(&start).copied()
    }
}
