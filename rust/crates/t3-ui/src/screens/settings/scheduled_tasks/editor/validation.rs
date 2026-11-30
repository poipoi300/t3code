use std::sync::LazyLock;

use jiff::{
    Timestamp,
    civil::DateTime,
    tz::{AmbiguousOffset, TimeZone},
};
use regex::Regex;
use t3_contracts::base_schemas::TrimmedNonEmptyString;

const INVALID_DATE: &str = "Pick a date and time.";

static DEDUPE_PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\{\{\s*(?:(?:body|headers|query)(?:\.[^{}.\s]+)*|request)\s*\}\}")
        .expect("webhook dedupe placeholder pattern")
});

pub(super) fn local_run_at(saved: &str, zone: &TimeZone) -> Option<DateTime> {
    Some(
        saved
            .parse::<Timestamp>()
            .ok()?
            .to_zoned(zone.clone())
            .datetime(),
    )
}

pub(super) fn once_run_at(
    date: &str,
    time: Option<nsh_base::TimeOfDay>,
    saved: Option<&str>,
    zone: &TimeZone,
) -> Result<TrimmedNonEmptyString, &'static str> {
    let date = parse_date(date).ok_or(INVALID_DATE)?;
    let time = time.ok_or(INVALID_DATE)?.0.format("%H:%M").to_string();
    let local = format!("{date}T{time}")
        .parse::<DateTime>()
        .map_err(|_| INVALID_DATE)?;
    let saved_local = saved.and_then(|saved| local_run_at(saved, zone));
    if let Some((saved, original)) = saved.zip(saved_local)
        && original.date() == local.date()
        && original.hour() == local.hour()
        && original.minute() == local.minute()
    {
        return Ok(TrimmedNonEmptyString(saved.to_owned()));
    }
    let ambiguous = zone.to_ambiguous_timestamp(local);
    let timestamp = match ambiguous.offset() {
        AmbiguousOffset::Gap { .. } => {
            return Err("That time does not exist in your time zone.");
        }
        AmbiguousOffset::Fold { after, .. }
            if saved
                .and_then(|saved| saved.parse::<Timestamp>().ok())
                .is_some_and(|saved| zone.to_offset(saved) == after) =>
        {
            ambiguous.later()
        }
        _ => ambiguous.earlier(),
    }
    .map_err(|_| INVALID_DATE)?;
    (0..=9999)
        .contains(&timestamp.to_zoned(TimeZone::UTC).year())
        .then(|| TrimmedNonEmptyString(format!("{timestamp:.3}")))
        .ok_or(INVALID_DATE)
}

pub(super) fn parse_date(input: &str) -> Option<jiff::civil::Date> {
    let date = input.parse::<jiff::civil::Date>().ok()?;
    // The picker accepts four-digit, positive civil years, like datetime-local.
    (date.year() > 0 && date.to_string() == input).then_some(date)
}

pub(super) fn is_webhook_dedupe_template(template: &str) -> bool {
    if !DEDUPE_PLACEHOLDER.is_match(template) {
        return false;
    }
    let remainder = DEDUPE_PLACEHOLDER.replace_all(template, "");
    !remainder.contains("{{") && !remainder.contains("}}")
}
