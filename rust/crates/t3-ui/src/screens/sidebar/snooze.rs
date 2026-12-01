//! Port of CustomSnoozeDialog.tsx, using the client's date and duration validation.

use std::rc::Rc;

use futures::channel::oneshot;
use futures::future::LocalBoxFuture;
use nsh_core::prelude::*;
use t3_client::thread_views::shelves::{
    resolve_custom_snooze_date, resolve_custom_snooze_duration,
};
use t3_client::types::ThreadKey;
use t3_contracts::wire::WireDateTime;
use t3_i18n::{CalendarDay, DateFormat, format::civil};

use super::{
    actions::{self, SidebarActionDispatch, ThreadActionMenu},
    row::RowThreadActions,
};

use crate::{
    i18n::{Text, t},
    screens::settings::{
        shell::{open_settings_target, settings_select},
        snooze::{snooze_time_zone, wall_zone},
    },
    state::nav::SettingsPage,
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        calendar::{CalendarOptions, calendar},
        dialog::{self, FooterVariant, MaxWidth, PopupOptions},
        icon::{Icon, icon_with_class},
        menu::{self, MenuOptions},
        popover::{PopoverOptions, popover, popover_create_handle},
        slider::{NumberFieldProps, NumberFieldSize, number_field_control},
    },
};

pub(super) type Choice = LocalBoxFuture<'static, Option<WireDateTime>>;

#[derive(Clone, Copy)]
struct Request {
    open: Signal<bool>,
    reply: Stored<Option<oneshot::Sender<Option<WireDateTime>>>>,
}

pub(super) fn request() -> Option<Choice> {
    let request = use_context::<Request>()?;
    let (send, receive) = oneshot::channel();
    request.reply.replace(Some(send));
    request.open.set(true);
    Some(Box::pin(async move { receive.await.ok().flatten() }))
}

pub(super) fn dialog_host() -> impl IntoElement {
    let request = Request {
        open: signal(false),
        reply: stored(None),
    };
    provide_context(request);
    let close = move |value| {
        if let Some(send) = request.reply.with(Option::take) {
            let _ = send.send(value);
        }
        request.open.set(false);
    };
    dialog::dialog(request.open, move |state| {
        state.on_open_change(move |open| {
            if !open {
                close(None);
            }
        });
        dialog::dialog_popup(
            state,
            PopupOptions {
                max_width: MaxWidth::Md,
                ..Default::default()
            },
            move || {
                let initial = local_civil(now() + 3_600_000);
                let date = signal(initial.day);
                let initial_time = format!("{:02}:{:02}:00", initial.hour, initial.minute);
                let time = signal(initial_time.parse().ok().map(nsh_base::TimeOfDay));
                let amount = signal(Some(2.0));
                let unit = signal(String::from("hours"));
                let duration = signal(false);
                let invalid = signal(false);
                let mode = |is_duration, label| {
                    nsh_base::toggle()
                        .accessibility_label(t(label))
                        .pressed(move || duration.get() == is_duration)
                        .on_change(move |_: &bool| {
                            duration.set(is_duration);
                            invalid.set(false);
                        })
                        .app_class(tw("flex-1 rounded-md px-2 py-1 text-sm"))
                        .child(text(t(label)))
                };
                view()
                    .app_class(tw("flex min-h-0 flex-col"))
                    .child(dialog::dialog_header(
                        state,
                        view()
                            .child(dialog::dialog_title(state, || Text::from("Custom snooze")))
                            .child(dialog::dialog_description(state, || {
                                Text::from("Choose when snoozed threads return to your inbox.")
                            })),
                    ))
                    .child(dialog::dialog_panel(
                        state,
                        view()
                            .app_class(tw("flex flex-col gap-4"))
                            .child(
                                view()
                                    .role(AccessibilityRole::Group)
                                    .label(t("Schedule type"))
                                    .app_class(tw("flex w-full flex-row gap-2"))
                                    .child(mode(false, "Date and time"))
                                    .child(mode(true, "Duration")),
                            )
                            .child(
                                when(
                                    move || duration.get(),
                                    move || duration_fields(amount, unit, invalid),
                                )
                                .otherwise(move || {
                                    view()
                                        .app_class(tw("grid grid-cols-1 gap-3 sm:grid-cols-2"))
                                        .child(date_field(date, invalid))
                                        .child(time_field(time, invalid))
                                }),
                            )
                            .child(when(
                                move || invalid.get(),
                                move || {
                                    let message = move || {
                                        if duration.get() {
                                            t("Enter a positive duration.")
                                        } else {
                                            t("Choose a valid date and time in the future.")
                                        }
                                    };
                                    view().role(AccessibilityRole::Alert).label(message).child(
                                        text(message).app_class(tw("text-sm text-destructive")),
                                    )
                                },
                            )),
                    ))
                    .child(dialog::dialog_footer(
                        state,
                        FooterVariant::Default,
                        view()
                            .child(button(
                                ButtonContent::IconLabel {
                                    icon: Icon::Settings2,
                                    label: t("Edit snooze options"),
                                },
                                ButtonVariant::GhostMuted,
                                ButtonSize::Default,
                                || false,
                                move || {
                                    close(None);
                                    open_settings_target(SettingsPage::Threads, "snooze-options");
                                },
                            ))
                            .child(dialog::dialog_close(
                                state,
                                ButtonContent::Label(t("Cancel")),
                                ButtonVariant::Outline,
                                ButtonSize::Default,
                                || false,
                            ))
                            .child(button(
                                ButtonContent::Label(t("Snooze")),
                                ButtonVariant::Default,
                                ButtonSize::Default,
                                || false,
                                move || {
                                    let now = now();
                                    let wake = if duration.get_untracked() {
                                        let unit_ms = match unit.get_untracked().as_str() {
                                            "minutes" => 60_000,
                                            "days" => 86_400_000,
                                            _ => 3_600_000,
                                        };
                                        amount.get_untracked().and_then(|amount| {
                                            resolve_custom_snooze_duration(
                                                &amount.to_string(),
                                                unit_ms,
                                                now,
                                            )
                                        })
                                    } else {
                                        time.get_untracked().and_then(|time| {
                                            resolve_custom_snooze_date(
                                                &date_string(date.get_untracked()),
                                                &time.0.format("%H:%M").to_string(),
                                                now,
                                                local_epoch,
                                                local_date_time,
                                            )
                                        })
                                    };
                                    if let Some(wake) = wake {
                                        close(Some(WireDateTime(
                                            t3_client::time::iso_from_epoch_ms(wake as u64),
                                        )));
                                    } else {
                                        invalid.set(true);
                                    }
                                },
                            )),
                    ))
            },
        )
    })
}

pub(super) fn row_menu(
    client: Rc<dyn RowThreadActions>,
    key: Memo<Option<ThreadKey>>,
    dispatch: SidebarActionDispatch,
) -> impl IntoElement {
    let open = signal(false);
    let opened_at = signal(now());
    effect(move || {
        if open.get() {
            opened_at.set(now());
        }
    });
    let menus = client.clone();
    let prepared = computed(move || {
        let key = key.get()?;
        Some(menus.sidebar_menu(&[key], opened_at.get(), false))
    });
    let model = computed(move || {
        prepared.with(|menu| {
            let (menu, _) = menu.as_ref()?;
            let item = menu.items.iter().find(|item| item.id == "snooze")?;
            Some(ThreadActionMenu {
                items: item.children.clone()?,
                unavailable_reason: menu.unavailable_reason.clone(),
            })
        })
    });
    menu::menu(
        nsh_base::button()
            .accessibility_label(t("Snooze thread"))
            .app_class(move || tw(&crate::theme::cn([
                Some("absolute inset-y-0 right-0 inline-flex h-6 items-center rounded-md px-1.5 text-muted-foreground opacity-0 pointer-events-none hover:text-foreground"),
                Some("focus-visible:static focus-visible:opacity-100 focus-visible:pointer-events-auto focus-visible:ring-2 focus-visible:ring-ring"),
                Some("group-any-hover/sidebar-row:static group-any-hover/sidebar-row:opacity-100 group-any-hover/sidebar-row:pointer-events-auto"),
                Some("group-focus-visible/sidebar-row:static group-focus-visible/sidebar-row:opacity-100 group-focus-visible/sidebar-row:pointer-events-auto"),
                open.get().then_some("static opacity-100 pointer-events-auto"),
            ])))
            .child(icon_with_class(Icon::AlarmClock, "size-3.5")),
        MenuOptions { open: Some(open), ..Default::default() },
        actions::thread_action_menu_content(model, move |id| {
            if let Some(key) = key.get_untracked() {
                prepared.with_untracked(|menu| {
                    let shown = menu.as_ref().map_or(&[][..], |(_, shown)| shown.as_slice());
                    dispatch.run(client.clone(), vec![key], false, id, shown);
                });
            }
        }),
    )
}

const DAY_MS: i64 = 86_400_000;

fn date_field(date: Signal<CalendarDay>, invalid: Signal<bool>) -> impl IntoElement {
    let handle = popover_create_handle();
    view()
        .app_class(tw("flex min-w-0 flex-col gap-2"))
        .child(text(t("Date")).app_class(tw("text-sm font-medium")))
        .child(popover(
            handle,
            PopoverOptions { align: Align::Start, calendar: true, ..Default::default() },
            nsh_base::button()
                .accessibility_label(t("Choose snooze date"))
                .app_class(tw("flex h-9 w-full items-center justify-between gap-2 rounded-md border border-input px-2 text-sm sm:h-8"))
                .child(text(move || {
                    crate::i18n::formats().date(
                        DateFormat::MonthShortDayYear,
                        date.get().index * DAY_MS,
                        &t3_i18n::TimeZone::Utc,
                        None,
                    )
                }))
                .child(icon_with_class(Icon::Calendar, "size-4 text-muted-foreground")),
            move || {
                let today = local_civil(now()).day;
                let mut options = CalendarOptions::new(
                    computed(move || Some(date.get())),
                    computed(move || local_civil(crate::state::clock::now_ms().max(now())).day),
                    move |selected| {
                        if let Some(selected) = selected {
                            date.set(selected);
                            invalid.set(false);
                            handle.set_open(false);
                        }
                    },
                );
                options.required = true;
                options.disabled_before = Some(today);
                options.week_starts_on = locale_settings().first_day_of_week.number() % 7;
                calendar(options).into_element()
            },
        ))
}

fn time_field(
    time: Signal<Option<nsh_base::TimeOfDay>>,
    invalid: Signal<bool>,
) -> impl IntoElement {
    view()
        .app_class(tw("flex min-w-0 flex-col gap-2"))
        .child(text(t("Time")).app_class(tw("text-sm font-medium")))
        .child(
            crate::ui::input::time_input()
                .value(move || time.get())
                .accessibility_label(t("Time"))
                .hour_cycle(if locale_settings().hour_cycle.twelve_hour() {
                    nsh_base::HourCycle::H12
                } else {
                    nsh_base::HourCycle::H23
                })
                .on_change(move |value: &nsh_base::TimeOfDay| {
                    time.set(Some(*value));
                    invalid.set(false);
                })
                .app_class(tw(
                    "h-9 min-w-0 rounded-md border border-input px-2 text-sm sm:h-8",
                )),
        )
}

fn duration_fields(
    amount: Signal<Option<f64>>,
    unit: Signal<String>,
    invalid: Signal<bool>,
) -> impl IntoElement {
    let mut number = NumberFieldProps::new(t("Snooze for"), Prop::bind(move || amount.get()));
    number.min = Some(0.0).into();
    number.invalid = Prop::bind(move || invalid.get());
    view()
        .app_class(tw("grid grid-cols-1 gap-3 sm:grid-cols-2"))
        .child(
            view()
                .app_class(tw("flex min-w-0 flex-col gap-2"))
                .child(text(t("Snooze for")).app_class(tw("text-sm font-medium")))
                .child(number_field_control(
                    number,
                    NumberFieldSize::Default,
                    move |value| {
                        amount.set(value);
                        invalid.set(false);
                    },
                )),
        )
        .child(
            view()
                .app_class(tw("flex min-w-0 flex-col gap-2"))
                .child(text(t("Unit")).app_class(tw("text-sm font-medium")))
                .child(settings_select(
                    "Unit",
                    "w-full",
                    vec![
                        ("minutes", "Minutes".into()),
                        ("hours", "Hours".into()),
                        ("days", "Days".into()),
                    ],
                    move || unit.get(),
                    || false,
                    move |value| {
                        unit.set(value);
                        invalid.set(false);
                    },
                )),
        )
}

fn now() -> i64 {
    nsh_core::time::unix_ms() as i64
}

fn local_civil(at: i64) -> t3_i18n::format::Civil {
    civil(at, &snooze_time_zone(locale_settings().time_zone.as_str()))
}

fn date_string(day: CalendarDay) -> String {
    format!("{:04}-{:02}-{:02}", day.year, day.month, day.day)
}

fn local_date_time(at: i64) -> (String, String) {
    let local = local_civil(at);
    (
        date_string(local.day),
        format!("{:02}:{:02}", local.hour, local.minute),
    )
}

fn local_epoch(date: &str, time: &str) -> Option<i64> {
    let local = format!("{date}T{time}:00")
        .parse::<jiff::civil::DateTime>()
        .ok()?;
    Some(
        wall_zone()
            .to_ambiguous_timestamp(local)
            .compatible()
            .ok()?
            .as_millisecond(),
    )
}
