//! Port of apps/web/src/components/sidebar/SidebarUpdateReleaseNotes.tsx's model, with the
//! bounds the Rust client adds for notes it reads from a remote release feed.
//!
//! The notes are untrusted remote Markdown. TypeScript renders them as React text, so a long or
//! hostile entry costs a layout and nothing more. The native view parses each entry as Markdown,
//! so every text is cut to a byte budget, stripped of control and bidirectional override
//! characters, and handed over as plain text when its nesting is deeper than the view should
//! build. Only the first [`MAX_RELEASE_NOTES`] releases and [`MAX_RELEASE_NOTE_ITEMS`] entries of
//! each are shown; the rest are counted into the "more on GitHub" links, as TypeScript counts the
//! entries the feed already left out.

use crate::view_logic::JsTrim;
use t3_contracts::ipc::{DesktopUpdateReleaseNoteSchema, DesktopUpdateStateSchema};
use t3_contracts::settings::WireNumber;

/// Releases shown; older ones join `omittedReleaseCount`.
pub const MAX_RELEASE_NOTES: usize = 6;
/// Entries shown per release; the rest join the release's "more changes" count.
pub const MAX_RELEASE_NOTE_ITEMS: usize = 12;
/// Bytes kept of one entry, footer or stats line.
pub const MAX_RELEASE_NOTE_TEXT_BYTES: usize = 1_000;
/// Bytes kept of a release's introduction.
pub const MAX_RELEASE_NOTE_INTRO_BYTES: usize = 4_000;
/// Bytes kept of a version or date, which are shown as plain text.
pub const MAX_RELEASE_NOTE_LABEL_BYTES: usize = 64;
/// Container and inline nesting a text may have and still be read as Markdown.
pub const MAX_RELEASE_NOTE_NESTING: usize = 6;

/// The release links point at this repository unless the build names another
/// (`T3CODE_DESKTOP_UPDATE_REPOSITORY`).
pub const DEFAULT_DESKTOP_RELEASE_REPOSITORY: &str = "pingdotgg/t3code";

/// One text of a release note, ready to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoteText {
    /// Markdown within the nesting budget.
    Markdown(String),
    /// Text too deeply nested to parse; shown as written.
    Plain(String),
}

impl NoteText {
    pub fn as_str(&self) -> &str {
        match self {
            NoteText::Markdown(text) | NoteText::Plain(text) => text,
        }
    }
}

/// The heading over one release's notes (`SidebarUpdateReleaseNotes`'s `<h3>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseHeading {
    /// A generated note for the version being offered: no heading.
    None,
    /// "What's changed", over the first hand-written note.
    WhatsChanged,
    /// "Changes in {version}", over a later hand-written note.
    ChangesIn(String),
    /// A generated note for another version: its version and, when known, its date.
    Version {
        version: String,
        released_at: Option<String>,
    },
}

/// What the link under one release says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseLinkLabel {
    /// The feed's own stats line (content).
    Stats(NoteText),
    /// "View release on GitHub".
    ViewRelease,
    /// "{count} more change(s) on GitHub".
    MoreChanges(u64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseNoteView {
    pub version: String,
    pub heading: ReleaseHeading,
    pub intro: Option<NoteText>,
    pub items: Vec<NoteText>,
    pub footer: Option<NoteText>,
    pub link_label: ReleaseLinkLabel,
    pub release_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseNotesView {
    /// The offered version and, when its note gives one, its release date.
    pub available: Option<(String, Option<String>)>,
    pub notes: Vec<ReleaseNoteView>,
    /// Older releases left out, by the feed or by [`MAX_RELEASE_NOTES`].
    pub omitted_releases: u64,
    pub history_url: String,
}

/// `getDesktopUpdateReleaseHistoryUrl`'s repository rule: `owner/name`, each a GitHub name
/// segment, or the default.
fn release_repository(configured: Option<&str>) -> &str {
    let valid = |segment: &str| {
        segment != "."
            && segment != ".."
            && !segment.is_empty()
            && segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    };
    let configured = configured.map(str::trim).unwrap_or_default();
    let mut parts = configured.split('/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(owner), Some(name), None) if valid(owner) && valid(name) => configured,
        _ => DEFAULT_DESKTOP_RELEASE_REPOSITORY,
    }
}

/// `getDesktopUpdateReleaseHistoryUrl`.
pub fn release_history_url(repository: Option<&str>) -> String {
    format!(
        "https://github.com/{}/releases",
        release_repository(repository)
    )
}

/// `getDesktopUpdateReleaseUrl`: the release's tag page, or `None` without a version. The
/// version comes from the update feed, so one longer than [`MAX_RELEASE_NOTE_LABEL_BYTES`] as
/// sent, or holding a control, invisible or line-separating character once trimmed, names no
/// release; what is kept is percent-encoded (`encodeURIComponent`) into one path segment.
pub fn release_url(version: Option<&str>, repository: Option<&str>) -> Option<String> {
    let version = version.filter(|v| v.len() <= MAX_RELEASE_NOTE_LABEL_BYTES)?;
    let version = Some(version.js_trim()).filter(|v| !v.is_empty())?;
    if version
        .chars()
        .any(|c| unsafe_char(c, false) || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return None;
    }
    let encoded: String =
        url::form_urlencoded::byte_serialize(version.as_bytes()).collect::<String>();
    // `encodeURIComponent` keeps these; form encoding writes a space as `+`.
    let encoded = encoded.replace('+', "%20");
    Some(format!(
        "{}/tag/v{encoded}",
        release_history_url(repository)
    ))
}

fn count(number: &WireNumber) -> u64 {
    match number {
        WireNumber::Finite(n) => {
            let value = n.value();
            if value.is_finite() && value > 0.0 {
                value.min(u32::MAX as f64) as u64
            } else {
                0
            }
        }
        WireNumber::NonFinite(_) => 0,
    }
}

/// Characters that can reorder or hide what a reader sees
/// ([`crate::view_logic::is_invisible_format`]), noncharacters, and controls other than a line
/// break.
fn unsafe_char(c: char, keep_newlines: bool) -> bool {
    crate::view_logic::is_invisible_format(c)
        || is_noncharacter(c)
        || (c.is_control() && !(keep_newlines && c == '\n'))
}

/// Unicode's 66 noncharacters: U+FDD0..=U+FDEF and the last two code points of each plane.
fn is_noncharacter(c: char) -> bool {
    let c = c as u32;
    (0xFDD0..=0xFDEF).contains(&c) || c & 0xFFFE == 0xFFFE
}

/// Text a Markdown parser decoded from a note that [`bound_text`] already filtered: an entity
/// such as `&#x202e;` decodes into a character that filter removes from the source, so it is
/// removed again here, with the same rules as the field's and no length bound.
pub fn strip_decoded(text: &str, keep_newlines: bool) -> String {
    text.chars()
        .filter_map(|c| clean_char(c, keep_newlines))
        .collect()
}

/// One character of a note as shown: carriage returns and Unicode line and paragraph separators
/// break a line as `\n` does, controls become spaces and other unsafe characters are dropped.
fn clean_char(c: char, keep_newlines: bool) -> Option<char> {
    let c = if matches!(c, '\r' | '\u{2028}' | '\u{2029}') {
        '\n'
    } else {
        c
    };
    if unsafe_char(c, keep_newlines) {
        c.is_control().then_some(' ')
    } else {
        Some(c)
    }
}

/// `text` with unsafe characters removed (controls become spaces) and cut to `limit` bytes at a
/// character boundary, marked with an ellipsis when cut.
pub fn bound_text(text: &str, limit: usize, keep_newlines: bool) -> String {
    let mut out = String::with_capacity(text.len().min(limit + 3));
    let mut cut = false;
    for c in text.chars().filter_map(|c| clean_char(c, keep_newlines)) {
        if out.len() + c.len_utf8() > limit {
            cut = true;
            break;
        }
        out.push(c);
    }
    if cut {
        out.truncate(out.trim_end().len());
        out.push('…');
    }
    out
}

/// How deep `text` nests as Markdown, over-estimated: the containers opening each line (quotes,
/// list items, indentation) plus the deepest run of open brackets, parentheses and emphasis
/// delimiters on it. A parser and a view both recurse on this depth.
pub fn markdown_nesting(text: &str) -> usize {
    let mut deepest = 0;
    for line in text.split('\n') {
        let mut containers = 0;
        let mut rest = line;
        loop {
            let trimmed = rest.trim_start_matches([' ', '\t']);
            let indent = rest.len() - trimmed.len();
            containers += indent / 2;
            rest = trimmed;
            if let Some(after) = rest.strip_prefix('>') {
                containers += 1;
                rest = after;
                continue;
            }
            let digits = rest.chars().take_while(char::is_ascii_digit).count();
            let marker = if digits > 0 {
                rest[digits..]
                    .strip_prefix(['.', ')'])
                    .filter(|after| after.starts_with([' ', '\t']) || after.is_empty())
            } else {
                rest.strip_prefix(['-', '*', '+'])
                    .filter(|after| after.starts_with([' ', '\t']))
            };
            match marker {
                Some(after) => {
                    containers += 1;
                    rest = after;
                }
                None => break,
            }
        }
        let mut open = 0usize;
        let mut inline = 0usize;
        let mut run = 0usize;
        let mut previous = None;
        let mut escaped = false;
        for c in rest.chars() {
            if escaped {
                escaped = false;
                previous = None;
                run = 0;
                continue;
            }
            match c {
                '\\' => escaped = true,
                '[' | '(' => open += 1,
                ']' | ')' => open = open.saturating_sub(1),
                _ => {}
            }
            if matches!(c, '*' | '_' | '~') {
                run = if previous == Some(c) { run + 1 } else { 1 };
            } else {
                run = 0;
            }
            previous = Some(c);
            inline = inline.max(open + run);
        }
        deepest = deepest.max(containers + inline);
    }
    deepest
}

fn note_text(text: &str, limit: usize, keep_newlines: bool) -> NoteText {
    let bounded = bound_text(text, limit, keep_newlines);
    if markdown_nesting(&bounded) > MAX_RELEASE_NOTE_NESTING {
        NoteText::Plain(bounded)
    } else {
        NoteText::Markdown(bounded)
    }
}

fn label(text: &str) -> String {
    bound_text(text, MAX_RELEASE_NOTE_LABEL_BYTES, false)
}

fn optional(text: Option<&String>, limit: usize, keep_newlines: bool) -> Option<NoteText> {
    text.filter(|t| !t.trim().is_empty())
        .map(|t| note_text(t, limit, keep_newlines))
}

fn note_view(
    note: &DesktopUpdateReleaseNoteSchema,
    index: usize,
    available: Option<&str>,
    repository: Option<&str>,
) -> ReleaseNoteView {
    let version = label(&note.version);
    let shown = note.items.len().min(MAX_RELEASE_NOTE_ITEMS);
    let total = count(&note.total_items).max(note.items.len() as u64);
    let omitted = total.saturating_sub(shown as u64);
    let generated = note.stats.is_some() || note.intro.is_some();
    let heading = if generated {
        if available == Some(note.version.as_str()) {
            ReleaseHeading::None
        } else {
            ReleaseHeading::Version {
                version: version.clone(),
                released_at: note.released_at.as_deref().map(label),
            }
        }
    } else if index == 0 {
        ReleaseHeading::WhatsChanged
    } else {
        ReleaseHeading::ChangesIn(version.clone())
    };
    let link_label = match note.stats.as_ref() {
        Some(stats) => {
            ReleaseLinkLabel::Stats(note_text(stats, MAX_RELEASE_NOTE_TEXT_BYTES, false))
        }
        None if omitted == 0 => ReleaseLinkLabel::ViewRelease,
        None => ReleaseLinkLabel::MoreChanges(omitted),
    };
    ReleaseNoteView {
        release_url: release_url(Some(&note.version), repository),
        version,
        heading,
        intro: optional(note.intro.as_ref(), MAX_RELEASE_NOTE_INTRO_BYTES, true),
        // An intro replaces the list, as TypeScript renders one or the other.
        items: if note.intro.is_some() {
            Vec::new()
        } else {
            note.items[..shown]
                .iter()
                .map(|item| note_text(item, MAX_RELEASE_NOTE_TEXT_BYTES, false))
                .collect()
        },
        footer: optional(note.footer.as_ref(), MAX_RELEASE_NOTE_TEXT_BYTES, false),
        link_label,
    }
}

/// The notes `SidebarUpdateReleaseNotes` shows for `state`, bounded; `None` without notes (the
/// control then shows its tooltip).
pub fn release_notes(
    state: &DesktopUpdateStateSchema,
    repository: Option<&str>,
) -> Option<ReleaseNotesView> {
    if state.release_notes.is_empty() {
        return None;
    }
    let available = state.available_version.as_deref();
    let shown = state.release_notes.len().min(MAX_RELEASE_NOTES);
    let notes = state.release_notes[..shown]
        .iter()
        .enumerate()
        .map(|(index, note)| note_view(note, index, available, repository))
        .collect();
    let released_at = state
        .release_notes
        .iter()
        .find(|note| Some(note.version.as_str()) == available)
        .and_then(|note| note.released_at.as_deref().map(label));
    Some(ReleaseNotesView {
        available: available.map(|version| (label(version), released_at)),
        notes,
        omitted_releases: count(&state.omitted_release_count)
            .saturating_add((state.release_notes.len() - shown) as u64),
        history_url: release_history_url(repository),
    })
}

/// `formatReleaseAge` for a build day (`YYYY-MM-DD`): "today" or the days since, from
/// `today_days` (days since the Unix epoch, UTC). Feed timestamps are the caller's to format.
pub fn release_age_days(released_at: &str, today_days: i64) -> Option<i64> {
    let bytes = released_at.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let number = |range: std::ops::Range<usize>| released_at.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some((today_days - days_from_civil(year, month, day)).max(0))
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use t3_contracts::ipc::{
        DesktopRuntimeArchSchema, DesktopUpdateChannelSchema, DesktopUpdateStatusSchema,
    };
    use t3_contracts::wire::JsNumber;

    fn number(value: f64) -> WireNumber {
        WireNumber::Finite(JsNumber::from_f64(value).expect("finite"))
    }

    fn note(version: &str, items: &[&str], total: f64) -> DesktopUpdateReleaseNoteSchema {
        DesktopUpdateReleaseNoteSchema {
            version: version.into(),
            items: items.iter().map(|item| (*item).to_owned()).collect(),
            total_items: number(total),
            released_at: None,
            intro: None,
            stats: None,
            footer: None,
        }
    }

    fn state(notes: Vec<DesktopUpdateReleaseNoteSchema>, omitted: f64) -> DesktopUpdateStateSchema {
        DesktopUpdateStateSchema {
            enabled: true,
            status: DesktopUpdateStatusSchema::Available,
            channel: DesktopUpdateChannelSchema::Latest,
            current_version: "1.0.0".into(),
            host_arch: DesktopRuntimeArchSchema::X64,
            app_arch: DesktopRuntimeArchSchema::X64,
            running_under_arm64_translation: false,
            available_version: Some("1.2.0".into()),
            downloaded_version: None,
            release_notes: notes,
            omitted_release_count: number(omitted),
            download_percent: None,
            checked_at: None,
            message: None,
            error_context: None,
            can_retry: false,
            not_applied_version: None,
        }
    }

    #[test]
    fn headings_and_link_labels_follow_the_web() {
        let mut generated = note("1.2.0", &[], 0.0);
        generated.stats = Some("12 commits".into());
        generated.released_at = Some("2026-12-01".into());
        let mut older = note("1.1.5", &[], 0.0);
        older.intro = Some("Intro".into());
        older.released_at = Some("2026-11-20".into());
        let view = release_notes(
            &state(
                vec![
                    note("1.2.1", &["a"], 1.0),
                    note("1.1.0", &["a", "b"], 5.0),
                    generated,
                    older,
                ],
                2.0,
            ),
            None,
        )
        .unwrap();
        assert_eq!(view.notes[0].heading, ReleaseHeading::WhatsChanged);
        assert_eq!(view.notes[0].link_label, ReleaseLinkLabel::ViewRelease);
        assert_eq!(
            view.notes[0].release_url.as_deref(),
            Some("https://github.com/pingdotgg/t3code/releases/tag/v1.2.1")
        );
        assert_eq!(
            view.notes[1].heading,
            ReleaseHeading::ChangesIn("1.1.0".into())
        );
        assert_eq!(view.notes[1].link_label, ReleaseLinkLabel::MoreChanges(3));
        assert_eq!(view.notes[2].heading, ReleaseHeading::None);
        assert_eq!(
            view.notes[2].link_label,
            ReleaseLinkLabel::Stats(NoteText::Markdown("12 commits".into()))
        );
        assert_eq!(
            view.notes[3].heading,
            ReleaseHeading::Version {
                version: "1.1.5".into(),
                released_at: Some("2026-11-20".into())
            }
        );
        assert!(view.notes[3].items.is_empty());
        assert_eq!(
            view.available,
            Some(("1.2.0".into(), Some("2026-12-01".into())))
        );
        assert_eq!(view.omitted_releases, 2);
        assert_eq!(
            view.history_url,
            "https://github.com/pingdotgg/t3code/releases"
        );
        assert!(release_notes(&state(vec![], 0.0), None).is_none());
    }

    #[test]
    fn huge_notes_are_cut_to_their_budgets() {
        let huge = "x".repeat(5 * 1024 * 1024);
        let items: Vec<&str> = std::iter::repeat_n(huge.as_str(), 40).collect();
        let notes = (0..20)
            .map(|index| note(&format!("1.{index}.0"), &items, 40.0))
            .collect();
        let view = release_notes(&state(notes, 3.0), None).unwrap();
        assert_eq!(view.notes.len(), MAX_RELEASE_NOTES);
        assert_eq!(view.omitted_releases, 3 + 20 - MAX_RELEASE_NOTES as u64);
        for note in &view.notes {
            assert_eq!(note.items.len(), MAX_RELEASE_NOTE_ITEMS);
            assert_eq!(
                note.link_label,
                ReleaseLinkLabel::MoreChanges(40 - MAX_RELEASE_NOTE_ITEMS as u64)
            );
            for item in &note.items {
                assert!(item.as_str().len() <= MAX_RELEASE_NOTE_TEXT_BYTES + '…'.len_utf8());
                assert!(item.as_str().ends_with('…'));
            }
        }
        let long_version = "9".repeat(10_000);
        let view =
            release_notes(&state(vec![note(&long_version, &["a"], 1.0)], 0.0), None).unwrap();
        assert!(view.notes[0].version.len() <= MAX_RELEASE_NOTE_LABEL_BYTES + 3);
    }

    #[test]
    fn cuts_fall_on_character_boundaries() {
        let text = "é".repeat(600);
        let cut = bound_text(&text, 7, false);
        assert_eq!(cut, "ééé…");
    }

    #[test]
    fn deep_nesting_is_shown_as_written() {
        for hostile in [
            ">".repeat(500),
            "[".repeat(500),
            "*".repeat(500),
            "- ".repeat(200),
            format!("{}x", "  ".repeat(200)),
            "1. ".repeat(100),
        ] {
            let view =
                release_notes(&state(vec![note("1.2.0", &[&hostile], 1.0)], 0.0), None).unwrap();
            assert!(
                matches!(view.notes[0].items[0], NoteText::Plain(_)),
                "{hostile:.20} stayed Markdown"
            );
        }
        for ordinary in [
            "**Composer** keeps drafts ([#123](https://github.com/o/r/pull/123))",
            "Fixes `Vec<T>` handling",
            "- a nested *item* with __bold__",
            "> quoted",
        ] {
            assert_eq!(
                note_text(ordinary, MAX_RELEASE_NOTE_TEXT_BYTES, false),
                NoteText::Markdown(ordinary.into())
            );
        }
    }

    #[test]
    fn controls_and_reordering_characters_are_removed() {
        assert_eq!(
            bound_text("a\u{202E}b\u{2066}c\u{200B}d\u{7}e\nf", 100, false),
            "abcd e f"
        );
        assert_eq!(bound_text("a\r\nb", 100, true), "a\n\nb");
    }

    #[test]
    fn release_links_use_a_valid_configured_repository_only() {
        assert_eq!(
            release_url(Some(" 1.2.0 beta "), Some("acme/fork")).as_deref(),
            Some("https://github.com/acme/fork/releases/tag/v1.2.0%20beta")
        );
        for invalid in [
            "acme",
            "acme/fork/extra",
            "../x",
            "acme/..",
            "a b/c",
            "evil.com/x?",
        ] {
            assert_eq!(
                release_history_url(Some(invalid)),
                "https://github.com/pingdotgg/t3code/releases",
                "{invalid}"
            );
        }
        assert_eq!(release_url(Some("  "), None), None);
        assert_eq!(
            release_url(Some("1.0.0/../../evil"), None).as_deref(),
            Some("https://github.com/pingdotgg/t3code/releases/tag/v1.0.0%2F..%2F..%2Fevil")
        );
    }

    #[test]
    fn an_entry_keeps_one_thousand_bytes() {
        // Concrete sizes, not the constant: a budget raised by mistake fails here.
        let kept = "a".repeat(1_000);
        assert_eq!(bound_text(&kept, MAX_RELEASE_NOTE_TEXT_BYTES, false), kept);
        let over = "a".repeat(1_001);
        assert_eq!(
            bound_text(&over, MAX_RELEASE_NOTE_TEXT_BYTES, false),
            format!("{}…", "a".repeat(1_000))
        );
        let view = release_notes(
            &state(vec![note("1.2.0", &[&"b".repeat(50_000)], 1.0)], 0.0),
            None,
        )
        .unwrap();
        assert_eq!(view.notes[0].items[0].as_str().len(), 1_003);
    }

    #[test]
    fn invisible_and_separator_characters_are_removed() {
        // Arabic letter mark, word joiner, soft hyphen: invisible. Line and paragraph
        // separators break a line as `\n` does.
        assert_eq!(
            bound_text("a\u{061C}b\u{2060}c\u{00AD}d\u{2028}e\u{2029}f", 100, false),
            "abcd e f"
        );
        assert_eq!(bound_text("a\u{2028}b\u{2029}c", 100, true), "a\nb\nc");
    }

    #[test]
    fn a_release_link_trims_the_version_as_javascript_does() {
        const CLEAN: &str = "https://github.com/pingdotgg/t3code/releases/tag/v1.2.0";
        // `String.prototype.trim` removes a byte-order mark and keeps U+0085, a control.
        for (version, expected) in [
            ("\u{feff}1.2.0", Some(CLEAN)),
            ("1.2.0\u{feff}", Some(CLEAN)),
            ("\u{a0}1.2.0\u{3000}", Some(CLEAN)),
            ("\u{85}1.2.0", None),
            ("1.2.0\u{85}", None),
            ("1.\u{feff}2.0", None),
        ] {
            assert_eq!(
                release_url(Some(version), None).as_deref(),
                expected,
                "{version:?}"
            );
        }
    }

    #[test]
    fn noncharacters_are_removed_from_notes_and_versions() {
        let text = "a\u{fdd0}b\u{fdef}c\u{fffe}d\u{ffff}e\u{10ffff}f";
        assert_eq!(bound_text(text, 100, false), "abcdef");
        assert_eq!(strip_decoded(text, true), "abcdef");
        assert_eq!(release_url(Some("1.2.0\u{fdd0}"), None), None);
        // Neighbours of the noncharacters stay.
        assert_eq!(
            bound_text("\u{fdcf}\u{fdf0}\u{fffd}", 100, false),
            "\u{fdcf}\u{fdf0}\u{fffd}"
        );
    }

    #[test]
    fn decoded_text_breaks_lines_only_where_the_field_keeps_them() {
        assert_eq!(strip_decoded("a\u{2028}b\u{2029}c\rd", true), "a\nb\nc\nd");
        assert_eq!(
            strip_decoded("a\u{2028}b\u{2029}c\nd\u{7}e", false),
            "a b c d e"
        );
    }

    /// `release_url` trims with the shared `JsTrim`, and `strip_decoded` shares `bound_text`'s
    /// per-character filter. The private copies they replaced, kept here as references, agree
    /// with them on every code point (U+0085 and the byte-order mark included).
    #[test]
    fn the_shared_helpers_match_the_copies_they_replaced_on_every_code_point() {
        fn old_trim(text: &str) -> &str {
            text.trim_matches(|c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}'))
        }
        fn old_strip_decoded(text: &str, keep_newlines: bool) -> String {
            text.chars()
                .filter_map(|c| {
                    let c = if matches!(c, '\r' | '\u{2028}' | '\u{2029}') {
                        '\n'
                    } else {
                        c
                    };
                    if unsafe_char(c, keep_newlines) {
                        c.is_control().then_some(' ')
                    } else {
                        Some(c)
                    }
                })
                .collect()
        }
        for c in (0..=0x10_ffff).filter_map(char::from_u32) {
            let text = format!("{c}x{c}");
            assert_eq!(
                text.js_trim(),
                old_trim(&text),
                "trim of U+{:04X}",
                c as u32
            );
            for keep_newlines in [false, true] {
                let expected = old_strip_decoded(&text, keep_newlines);
                assert_eq!(
                    strip_decoded(&text, keep_newlines),
                    expected,
                    "strip_decoded of U+{:04X}",
                    c as u32
                );
                // `bound_text` without a bound is the field filter `strip_decoded` repeats.
                assert_eq!(
                    bound_text(&text, usize::MAX / 2, keep_newlines),
                    expected,
                    "bound_text of U+{:04X}",
                    c as u32
                );
            }
        }
    }

    #[test]
    fn a_release_link_bounds_the_version_as_the_feed_sent_it() {
        // Padding does not stretch the 64-byte bound: the feed's string is measured whole.
        let padded = format!("{}1.2.0", " ".repeat(5 * 1024 * 1024));
        assert_eq!(release_url(Some(&padded), None), None);
        let view = release_notes(&state(vec![note(&padded, &["a"], 1.0)], 0.0), None).unwrap();
        assert_eq!(view.notes[0].release_url, None);
        // A line or paragraph separator inside a version names no release.
        for separated in ["1.\u{2028}2.0", "1.\u{2029}2.0"] {
            assert_eq!(release_url(Some(separated), None), None, "{separated:?}");
        }
        // Surrounding whitespace within the bound is trimmed, as `getDesktopUpdateReleaseUrl`
        // trims it.
        assert_eq!(
            release_url(Some("\t1.2.0\n"), None).as_deref(),
            Some("https://github.com/pingdotgg/t3code/releases/tag/v1.2.0")
        );
    }

    #[test]
    fn a_release_link_names_a_bounded_clean_version_only() {
        // The reviewer's 5 MiB version: the label is cut and no link is built from it.
        let huge = "1".repeat(5 * 1024 * 1024);
        let view = release_notes(&state(vec![note(&huge, &["a"], 1.0)], 0.0), None).unwrap();
        assert!(view.notes[0].version.len() <= MAX_RELEASE_NOTE_LABEL_BYTES + 3);
        assert_eq!(view.notes[0].release_url, None);
        assert_eq!(release_url(Some(&huge), None), None);
        // 64 bytes is a version; 65 is not.
        let longest = "1".repeat(64);
        assert_eq!(
            release_url(Some(&longest), None),
            Some(format!(
                "https://github.com/pingdotgg/t3code/releases/tag/v{longest}"
            ))
        );
        assert_eq!(release_url(Some(&"1".repeat(65)), None), None);
        // A version that hides or reorders characters names no release.
        for hidden in ["1.2.0\u{202E}", "1.\u{200B}2.0", "1.2\n.0", "1.2.0\u{00AD}"] {
            assert_eq!(release_url(Some(hidden), None), None, "{hidden:?}");
            let view = release_notes(&state(vec![note(hidden, &["a"], 1.0)], 0.0), None).unwrap();
            assert_eq!(view.notes[0].release_url, None, "{hidden:?}");
        }
        // What is kept is percent-encoded into the path.
        let url = release_url(Some("1.0.0?x=1#y"), None).unwrap();
        assert_eq!(
            url,
            "https://github.com/pingdotgg/t3code/releases/tag/v1.0.0%3Fx%3D1%23y"
        );
        assert!(
            url::Url::parse(&url)
                .is_ok_and(|parsed| parsed.query().is_none() && parsed.fragment().is_none())
        );
    }

    #[test]
    fn build_days_read_as_days_ago() {
        let today = days_from_civil(2026, 12, 4);
        assert_eq!(release_age_days("2026-12-04", today), Some(0));
        assert_eq!(release_age_days("2026-12-02", today), Some(2));
        assert_eq!(release_age_days("2027-01-01", today), Some(0));
        assert_eq!(release_age_days("2026-12-04T00:00:00Z", today), None);
        assert_eq!(release_age_days("2026-13-01", today), None);
        assert_eq!(days_from_civil(1970, 1, 1), 0);
    }
}
