//! The selected provider's quota and the thread's context window.

use nsh_core::prelude::*;
use t3_client::{
    services::usage::overview::number, thread_views::threads::context_window::ContextWindowSnapshot,
};
use t3_contracts::{
    provider_usage_limits::{
        ServerProviderUsageLimits, ServerProviderUsageUnavailableReason, ServerProviderUsageWindow,
    },
    settings::TimestampFormat,
};

use super::thread_details_section;
use crate::{
    i18n::{Text, Value, formats, t, tr},
    theme::{cn, tw},
    ui::tooltip::{TooltipOptions, tooltip, tooltip_create_handle},
};

#[derive(Clone, Copy)]
enum Tone {
    Normal,
    Muted,
    Warning,
    Error,
}

struct Meter {
    fill: f64,
    tone: Tone,
    pace: Option<f64>,
    compact: Option<f64>,
}

pub(super) fn limits_section(
    limits: &ServerProviderUsageLimits,
    format: &TimestampFormat,
    now: i64,
    separated: Prop<bool>,
) -> impl IntoElement + use<> {
    let unavailable = limits.unavailable.as_ref().and_then(Option::as_ref);
    let notice = unavailable
        .map(|notice| {
            notice
                .message
                .as_ref()
                .and_then(Option::as_ref)
                .map_or_else(
                    || match notice.reason {
                        ServerProviderUsageUnavailableReason::Unsupported => {
                            t("This account has no subscription limits.")
                        }
                        ServerProviderUsageUnavailableReason::ProbeFailed => {
                            t("Could not read limits.")
                        }
                    },
                    |message| message.0.clone(),
                )
        })
        .or_else(|| limits.windows.is_empty().then(|| t("No limits reported.")));
    let rows = if let Some(notice) = notice {
        vec![row(
            t("Limits"),
            t("Unavailable"),
            t("Limits: Unavailable"),
            notice,
            None,
            Vec::new(),
        )]
    } else {
        limits
            .windows
            .iter()
            .map(|window| limit_row(window, format, now))
            .collect()
    };
    thread_details_section(Text::from("Usage limits"), separated, view().child(rows))
}

#[derive(Debug, PartialEq)]
struct LimitMeter {
    remaining: f64,
    reset: Option<i64>,
    pace: Option<(f64, &'static str)>,
}

fn limit_meter(window: &ServerProviderUsageWindow, now: i64) -> LimitMeter {
    let used = number(&window.used_percent);
    let reset = window
        .resets_at
        .as_ref()
        .and_then(Option::as_ref)
        .and_then(|at| t3_client::time::epoch_ms(&at.0));
    let pace = reset
        .zip(window.window_duration_mins.flatten())
        .filter(|(_, duration)| *duration > 0)
        .map(|(reset, duration)| {
            let share =
                (reset.saturating_sub(now) as f64 / (duration as f64 * 60_000.0)).clamp(0.0, 1.0);
            let gap = used - (1.0 - share) * 100.0;
            let label = if gap > 5.0 {
                "Ahead of pace"
            } else if gap < -5.0 {
                "Under pace"
            } else {
                "On pace"
            };
            ((share * 100.0).round(), label)
        });
    LimitMeter {
        remaining: (100.0 - used.clamp(0.0, 100.0)).round(),
        reset: reset.filter(|reset| *reset > now),
        pace,
    }
}

fn limit_row(window: &ServerProviderUsageWindow, format: &TimestampFormat, now: i64) -> AnyElement {
    let LimitMeter {
        remaining,
        reset,
        pace,
    } = limit_meter(window, now);
    let value = formats().percent(remaining / 100.0, 0);
    let label = window.label.0.clone();
    let description = tr(
        "{label}: {percent} left",
        &[
            ("label", Value::Text(label.clone())),
            ("percent", Value::Text(value.clone())),
        ],
    );
    let details = reset
        .map(|reset| reset_label(reset, now, format))
        .into_iter()
        .chain(pace.map(|(_, label)| t(label)))
        .collect();
    let tone = if remaining <= 10.0 {
        Tone::Error
    } else if remaining <= 20.0 {
        Tone::Warning
    } else {
        Tone::Normal
    };
    row(
        label,
        value,
        description.clone(),
        description,
        Some(Meter {
            fill: remaining,
            tone,
            pace: pace.map(|(percent, _)| percent),
            compact: None,
        }),
        details,
    )
}

fn reset_label(reset: i64, now: i64, format: &TimestampFormat) -> String {
    use t3_client::view_logic::session::timestamps::resolve_hour12;
    use t3_i18n::{DateFormat, TimeZone, format::civil};

    let minutes = reset.saturating_sub(now) / 60_000;
    let duration = match (minutes / 1440, minutes % 1440 / 60, minutes % 60) {
        (days, hours, _) if days > 0 => tr(
            "{days}d {hours}h",
            &[("days", Value::Int(days)), ("hours", Value::Int(hours))],
        ),
        (_, hours, minutes) if hours > 0 => tr(
            "{hours}h {minutes}m",
            &[
                ("hours", Value::Int(hours)),
                ("minutes", Value::Int(minutes)),
            ],
        ),
        (_, _, minutes) => tr("{minutes}m", &[("minutes", Value::Int(minutes))]),
    };
    let locale = locale_settings();
    let zone = TimeZone::Iana(locale.time_zone.as_str().to_owned());
    let hour12 = resolve_hour12(format, locale.hour_cycle.twelve_hour());
    let formats = formats();
    let today = civil(now, &zone).day;
    let day = civil(reset, &zone).day;
    let time = formats.date(DateFormat::TimeHm, reset, &zone, Some(hour12));
    let date = match day.index - today.index {
        0 => time,
        1 => tr("tomorrow at {time}", &[("time", Value::Text(time))]),
        _ => {
            let style = if today.year == day.year {
                DateFormat::MonthDayNumeric
            } else {
                DateFormat::MonthDayYearNumeric
            };
            format!("{} {time}", formats.date(style, reset, &zone, None))
        }
    };
    tr(
        "Resets in {duration} · {date}",
        &[
            ("duration", Value::Text(duration)),
            ("date", Value::Text(date)),
        ],
    )
}

pub(super) fn context_section(
    context: &ContextWindowSnapshot,
    separated: Prop<bool>,
) -> impl IntoElement + use<> {
    let max = context.usage.max_tokens.flatten().filter(|max| *max > 0);
    let threshold = context
        .usage
        .auto_compact_threshold
        .flatten()
        .filter(|n| *n > 0);
    let fill = context
        .used_percentage
        .map(|used| used.clamp(0.0, 100.0).round());
    let used = context.usage.used_tokens;
    let used_display = context_tokens(used);
    let description = fill.map_or_else(
        || {
            tr(
                "Context: {tokens} tokens used",
                &[("tokens", Value::Text(used_display.clone()))],
            )
        },
        |used| {
            tr(
                "Context: {percent} used",
                &[("percent", Value::Text(formats().percent(used / 100.0, 0)))],
            )
        },
    );
    let value = max.map_or_else(
        || used_display.clone(),
        |max| format!("{used_display} / {}", context_tokens(max)),
    );
    let compact = compaction_tick(threshold, max);
    let details = max
        .map(|max| {
            tr(
                "{used} of {max} tokens",
                &[
                    ("used", Value::Text(formats().decimal(used as f64))),
                    ("max", Value::Text(formats().decimal(max as f64))),
                ],
            )
        })
        .into_iter()
        .chain(threshold.map(|threshold| {
            tr(
                "Compacts automatically at about {tokens} tokens.",
                &[("tokens", Value::Text(formats().decimal(threshold as f64)))],
            )
        }))
        .collect();
    let meter = fill.map(|fill| Meter {
        fill,
        tone: if fill >= 90.0 {
            Tone::Error
        } else if fill >= 80.0 {
            Tone::Warning
        } else {
            Tone::Muted
        },
        pace: None,
        compact,
    });
    thread_details_section(
        Text::from("Context window"),
        separated,
        row(
            t("Context"),
            value,
            description.clone(),
            description,
            meter,
            details,
        ),
    )
}

fn compaction_tick(threshold: Option<u64>, max: Option<u64>) -> Option<f64> {
    threshold
        .zip(max)
        .filter(|(threshold, max)| *threshold > 0 && threshold < max)
        .map(|(threshold, max)| threshold as f64 / max as f64 * 100.0)
}

fn context_tokens(tokens: u64) -> String {
    if tokens < 1_000 {
        return tokens.to_string();
    }
    let tokens = tokens as f64;
    let (scaled, suffix) = if tokens < 10_000.0 {
        ((tokens / 100.0).round() / 10.0, "k")
    } else if tokens < 999_500.0 {
        ((tokens / 1_000.0).round(), "k")
    } else {
        ((tokens / 100_000.0).round() / 10.0, "m")
    };
    format!("{scaled}{suffix}")
}

/// `accessible` names the row; its tooltip reads `heading`, then `details`.
fn row(
    label: String,
    value: String,
    accessible: String,
    heading: String,
    meter: Option<Meter>,
    details: Vec<String>,
) -> AnyElement {
    let detail_rows = details
        .into_iter()
        .map(|detail| text(detail).app_class(tw("text-muted-foreground")))
        .collect::<Vec<_>>();
    let value_class = match meter.as_ref().map(|meter| meter.tone) {
        Some(Tone::Warning) => "text-warning-foreground",
        Some(Tone::Error) => "text-error-foreground",
        Some(_) => "text-foreground/80",
        None => "text-muted-foreground",
    };
    view()
        .app_class(tw("flex h-6 items-center gap-2.5 rounded-lg px-2.5 text-xs hover:bg-accent focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring"))
        .focusable(true)
        .label(accessible)
        .tooltip(tooltip(
            tooltip_create_handle(),
            TooltipOptions { side: Placement::Left, ..Default::default() },
            view().app_class(tw("flex flex-col")).child(text(heading)).child(detail_rows),
        ))
        .child(text(label).app_class(tw("w-20 shrink-0 truncate text-muted-foreground")))
        .child(meter.map(bar))
        .child(text(value).app_class(tw(&cn([Some(value_class), Some("ml-auto shrink-0 font-medium tabular-nums")]))))
        .into_element()
}

fn bar(meter: Meter) -> impl IntoElement {
    let color = match meter.tone {
        Tone::Normal => "bg-foreground/80",
        Tone::Muted => "bg-muted-foreground",
        Tone::Warning => "bg-warning",
        Tone::Error => "bg-error",
    };
    view()
        .app_class(tw(
            "relative h-[3px] min-w-12 flex-1 rounded-full bg-muted-foreground/30",
        ))
        .child((meter.fill > 0.0).then(|| {
            view()
                .app_class(tw(&cn([
                    Some(color),
                    Some("h-full min-w-[6px] rounded-full"),
                ])))
                .w(percentage((meter.fill / 100.0) as f32))
        }))
        .child(meter.pace.map(|pace| tick(pace, "thread-usage-pace")))
        .child(
            meter
                .compact
                .map(|compact| tick(compact, "thread-context-compaction")),
        )
}

fn tick(percent: f64, id: &str) -> impl IntoElement {
    view()
        .test_id(id)
        .app_class(tw("absolute -top-[3px] h-[9px] w-px bg-foreground/60"))
        .left(percentage((percent / 100.0) as f32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pace_allows_five_points_either_side_of_even() {
        // Three of five hours have passed: an even pace has used 60%.
        let now = t3_client::time::epoch_ms("2026-06-20T00:00:00.000Z").expect("instant");
        for (used, label) in [
            (66, "Ahead of pace"),
            (65, "On pace"),
            (55, "On pace"),
            (54, "Under pace"),
        ] {
            let window: ServerProviderUsageWindow = serde_json::from_value(serde_json::json!({
                "id":"session","kind":"session","label":"Session","usedPercent":used,
                "resetsAt":"2026-06-20T02:00:00.000Z","windowDurationMins":300,
            }))
            .expect("window");
            assert_eq!(
                limit_meter(&window, now).pace,
                Some((40.0, label)),
                "{used}"
            );
        }
    }
}
