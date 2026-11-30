use nsh_core::prelude::*;
use t3_contracts::{scheduled_task::*, wire::trim_js};

use super::{labeled_picker, nonempty, options, text_entry};
use crate::{
    i18n::{t, tr},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        icon::Icon,
    },
};

const TESTS: &[(&str, &str)] = &[
    ("equals", "equals"),
    ("notEquals", "does not equal"),
    ("in", "is one of"),
    ("startsWith", "starts with"),
    ("exists", "exists"),
];
const TOO_MANY: &str = "Use at most 16 webhook filters.";

#[derive(Clone, PartialEq)]
struct FilterText {
    path: String,
    op: String,
    value: String,
}

impl FilterText {
    fn from_filter(filter: &ScheduledTaskWebhookFilter) -> Self {
        use ScheduledTaskWebhookFilter::*;
        let (path, op, value) = match filter {
            Equals(filter) => (&filter.path, "equals", filter.value.clone()),
            NotEquals(filter) => (&filter.path, "notEquals", filter.value.clone()),
            StartsWith(filter) => (&filter.path, "startsWith", filter.value.clone()),
            In(filter) => (&filter.path, "in", filter.value.join(", ")),
            Exists(filter) => (&filter.path, "exists", String::new()),
        };
        Self {
            path: path.0.clone(),
            op: op.into(),
            value,
        }
    }

    fn parse(&self) -> Result<ScheduledTaskWebhookFilter, &'static str> {
        use ScheduledTaskWebhookFilter::*;
        let path = nonempty(&self.path)
            .filter(|path| matches!(path.0.split('.').next(), Some("body" | "headers" | "query")))
            .ok_or("Webhook filter paths must start with body, headers, or query.")?;
        Ok(match self.op.as_str() {
            "exists" => Exists(Box::new(ScheduledTaskWebhookFilterExists { path })),
            "in" => {
                let value = self
                    .value
                    .split(',')
                    .map(trim_js)
                    .filter(|part| !part.is_empty())
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                if value.is_empty() {
                    return Err(
                        "Use a non-empty list of values without commas or surrounding whitespace.",
                    );
                }
                In(Box::new(ScheduledTaskWebhookFilterIn { path, value }))
            }
            op => {
                let test = Box::new(ScheduledTaskWebhookFilterEquals {
                    path,
                    value: self.value.clone(),
                });
                match op {
                    "notEquals" => NotEquals(test),
                    "startsWith" => StartsWith(test),
                    _ => Equals(test),
                }
            }
        })
    }

    fn same_as(&self, saved: &Self) -> bool {
        self.path == saved.path
            && self.op == saved.op
            && (self.op == "exists" || self.value == saved.value)
    }
}

#[derive(Clone, Copy)]
pub(super) struct FilterRows {
    rows: Signal<Vec<Signal<FilterText>>>,
    saved: Stored<Vec<FilterText>>,
}

impl FilterRows {
    pub(super) fn new(filters: &[ScheduledTaskWebhookFilter]) -> Self {
        let saved: Vec<_> = filters.iter().map(FilterText::from_filter).collect();
        let rows = saved.iter().cloned().map(signal).collect();
        Self {
            rows: signal(rows),
            saved: stored(saved),
        }
    }

    pub(super) fn edited(self) -> Result<Option<ScheduledTaskWebhookFilters>, &'static str> {
        let rows = self.rows.get_untracked();
        if rows.len() > MAX_WEBHOOK_FILTERS {
            return Err(TOO_MANY);
        }
        let drafts: Vec<_> = rows.into_iter().map(|row| row.get_untracked()).collect();
        let filters = drafts
            .iter()
            .map(FilterText::parse)
            .collect::<Result<Vec<_>, _>>()?;
        let changed = self.saved.with(|saved| {
            drafts.len() != saved.len()
                || drafts.iter().zip(saved).any(|(now, old)| !now.same_as(old))
        });
        Ok(changed.then_some(filters))
    }
}

pub(super) fn fields(filters: FilterRows, saving: Signal<bool>) -> impl IntoElement {
    view()
        .app_class(tw("flex flex-col gap-2"))
        .child(
            view()
                .app_class(tw("flex flex-row items-center justify-between gap-2"))
                .child(text(t("Filters")).app_class(tw("text-sm font-medium")))
                .child(button(
                    ButtonContent::Label(t("Add filter")),
                    ButtonVariant::Outline,
                    ButtonSize::Sm,
                    move || {
                        saving.get() || filters.rows.with(|rows| rows.len() >= MAX_WEBHOOK_FILTERS)
                    },
                    move || {
                        if filters
                            .rows
                            .with_untracked(|rows| rows.len() < MAX_WEBHOOK_FILTERS)
                        {
                            let row = signal(FilterText {
                                path: String::new(),
                                op: "equals".into(),
                                value: String::new(),
                            });
                            filters.rows.update(|rows| rows.push(row));
                        }
                    },
                )),
        )
        .child(
            text(t(
                "Run only when every filter matches. Separate “is one of” values with commas.",
            ))
            .app_class(tw("text-xs text-muted-foreground")),
        )
        .child(crate::screens::settings::shell::region(
            move || filters.rows.get(),
            move |rows| {
                rows.into_iter()
                    .enumerate()
                    .map(|(index, row)| row_fields(filters, saving, index + 1, row).into_element())
                    .collect::<Vec<_>>()
            },
        ))
}

fn row_fields(
    filters: FilterRows,
    saving: Signal<bool>,
    index: usize,
    row: Signal<FilterText>,
) -> impl IntoElement {
    let label = move |key| tr(key, &[("index", t3_i18n::Value::Int(index as i64))]);
    view()
        .app_class(tw("flex flex-col gap-2"))
        .child(
            view()
                .app_class(tw("flex flex-row items-end gap-2"))
                .child(view().app_class(tw("min-w-0 flex-1")).child(text_entry(
                    label("Filter {index} path"),
                    move || row.with(|text| text.path.clone()),
                    move |path| row.update(|text| text.path = path),
                    saving,
                    false,
                )))
                .child(button(
                    ButtonContent::Icon {
                        icon: Icon::Trash2,
                        label: label("Remove filter {index}"),
                    },
                    ButtonVariant::Ghost,
                    ButtonSize::IconSm,
                    move || saving.get(),
                    move || {
                        filters
                            .rows
                            .update(|rows| rows.retain(|entry| entry != &row))
                    },
                )),
        )
        .child(
            view()
                .app_class(tw("flex flex-row items-start gap-2"))
                .child(labeled_picker(
                    label("Filter {index} test"),
                    options(TESTS),
                    move || row.with(|text| text.op.clone()),
                    move || saving.get(),
                    move |op| row.update(|text| text.op = op),
                ))
                .child(crate::screens::settings::shell::region(
                    move || row.with(|text| text.op != "exists"),
                    move |show| {
                        show.then(|| {
                            view().app_class(tw("min-w-0 flex-1")).child(text_entry(
                                label("Filter {index} value"),
                                move || row.with(|text| text.value.clone()),
                                move |value| row.update(|text| text.value = value),
                                saving,
                                false,
                            ))
                        })
                    },
                )),
        )
}
