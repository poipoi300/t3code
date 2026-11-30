use std::sync::LazyLock;

use jiff::{
    Timestamp,
    civil::DateTime,
    tz::{AmbiguousOffset, TimeZone},
};
use regex::Regex;
use t3_contracts::{
    base_schemas::TrimmedNonEmptyString,
    scheduled_task::{MAX_WEBHOOK_FILTERS, ScheduledTaskWebhookFilter},
    wire::trim_js,
};

const INVALID_DATE: &str = "Enter a valid date and time in YYYY-MM-DDTHH:MM format.";

static DATE_TIME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^[0-9]{4}-[0-9]{2}-[0-9]{2}T(?:[01][0-9]|2[0-3]):[0-5][0-9](?::[0-5][0-9](?:\.[0-9]+)?)?(Z|[+-](?:[01][0-9]|2[0-3]):[0-5][0-9])?$",
    )
    .expect("date and time pattern")
});

static DEDUPE_PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\{\{\s*(?:(?:body|headers|query)(?:\.[^{}.\s]+)*|request)\s*\}\}")
        .expect("webhook dedupe placeholder pattern")
});

fn schedule_zone(zone: Option<&str>) -> Result<TimeZone, &'static str> {
    zone.map(TimeZone::get)
        .transpose()
        .map(|zone| zone.unwrap_or(TimeZone::UTC))
        .map_err(|_| "This environment reports an unknown time zone.")
}

pub(super) fn local_run_at(saved: &str, zone: Option<&str>) -> Option<String> {
    DATE_TIME.captures(saved)?.get(1)?;
    let saved = saved.parse::<Timestamp>().ok()?;
    let local = saved.to_zoned(schedule_zone(zone).ok()?);
    Some(local.strftime("%Y-%m-%dT%H:%M").to_string())
}

pub(super) fn once_run_at(
    input: &str,
    saved: Option<&str>,
    zone: Option<&str>,
) -> Result<TrimmedNonEmptyString, &'static str> {
    let input = trim_js(input);
    let format = DATE_TIME.captures(input).ok_or(INVALID_DATE)?;
    if format.get(1).is_some() {
        let timestamp = input.parse::<Timestamp>().map_err(|_| INVALID_DATE)?;
        if !(0..=9999).contains(&timestamp.to_zoned(TimeZone::UTC).year()) {
            return Err(INVALID_DATE);
        }
        return Ok(TrimmedNonEmptyString(input.to_owned()));
    }
    let local = input.parse::<DateTime>().map_err(|_| INVALID_DATE)?;
    if let Some(saved) = saved
        && local_run_at(saved, zone).as_deref() == Some(input)
    {
        return Ok(TrimmedNonEmptyString(saved.to_owned()));
    }
    let zone = schedule_zone(zone)?;
    let ambiguous = zone.to_ambiguous_timestamp(local);
    let timestamp = match ambiguous.offset() {
        AmbiguousOffset::Gap { .. } => {
            return Err("That local time is skipped by a daylight-saving transition.");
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
    let run_at = format!("{timestamp:.3}");
    DATE_TIME
        .is_match(&run_at)
        .then_some(TrimmedNonEmptyString(run_at))
        .ok_or(INVALID_DATE)
}

pub(super) fn is_webhook_dedupe_template(template: &str) -> bool {
    if !DEDUPE_PLACEHOLDER.is_match(template) {
        return false;
    }
    let remainder = DEDUPE_PLACEHOLDER.replace_all(template, "");
    !remainder.contains("{{") && !remainder.contains("}}")
}

pub(super) fn validate_webhook_filters(
    filters: &[ScheduledTaskWebhookFilter],
) -> Result<(), &'static str> {
    if filters.len() > MAX_WEBHOOK_FILTERS {
        return Err("Use at most 16 webhook filters.");
    }
    for filter in filters {
        let path = match filter {
            ScheduledTaskWebhookFilter::Equals(filter)
            | ScheduledTaskWebhookFilter::NotEquals(filter)
            | ScheduledTaskWebhookFilter::StartsWith(filter) => &filter.path.0,
            ScheduledTaskWebhookFilter::In(filter) => {
                if filter.value.is_empty()
                    || filter.value.iter().any(|value| {
                        value.is_empty() || trim_js(value) != value || value.contains(',')
                    })
                {
                    return Err(
                        "Use a non-empty list of values without commas or surrounding whitespace.",
                    );
                }
                &filter.path.0
            }
            ScheduledTaskWebhookFilter::Exists(filter) => &filter.path.0,
        };
        let root = path.split('.').next();
        if !matches!(root, Some("body" | "headers" | "query")) {
            return Err("Webhook filter paths must start with body, headers, or query.");
        }
    }
    Ok(())
}
