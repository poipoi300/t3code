//! Port of apps/web/src/components/chat/ComposerBannerStack.tsx ComposerBannerStack.

use std::rc::Rc;
use std::time::Duration;

use nsh_core::element::text_measurer;
use nsh_core::prelude::*;

use crate::i18n::{Text as UiText, Value, formats, t, tr};
use crate::runtime::Shared;
use crate::theme::{cn, tw};
use crate::ui::alert::composer_banner as banner;
use crate::ui::button::{ButtonContent, ButtonSize, ButtonVariant, button};
use crate::ui::dialog::{
    ActionVariant, FooterVariant, alert_dialog, alert_dialog_action, alert_dialog_close,
    alert_dialog_description, alert_dialog_footer, alert_dialog_header, alert_dialog_popup,
    alert_dialog_title,
};
use crate::ui::icon::Icon;
use crate::ui::popover::{PopoverOptions, popover, popover_create_handle};
use t3_client::{
    composition::usage::ResetCreditTarget,
    services::{sessions::SessionBoundAction, usage::limits::ResetCreditChoice},
    thread_views::composer::banners::UsageLimitRecoveryState,
};
use t3_contracts::{
    provider_usage_limits::ProviderConsumeResetCreditOutcome, settings::TimestampFormat,
};

pub type Node = Rc<dyn Fn() -> AnyElement>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ComposerBannerGroup {
    Environment,
    #[default]
    Attention,
}

/// ReactNode slots retain rich children; plain text needs no caller renderer.
#[derive(Clone)]
pub struct NoticeContent {
    pub text: UiText,
    pub rich: Option<Node>,
}

impl From<UiText> for NoticeContent {
    fn from(text: UiText) -> Self {
        Self { text, rich: None }
    }
}

impl NoticeContent {
    fn element(&self) -> AnyElement {
        if let Some(rich) = &self.rich {
            rich()
        } else {
            let value = self.text.clone();
            text(move || value.resolve()).into_element()
        }
    }
}

/// Client-selected notices only. Send delivery failures belong to CMP-SEND's pending rows.
pub struct ComposerBannerStackItem {
    pub id: String,
    pub variant: banner::Variant,
    pub group: ComposerBannerGroup,
    pub icon: Icon,
    pub custom_icon: Option<Node>,
    pub title: NoticeContent,
    pub description: Option<NoticeContent>,
    pub children: Option<Node>,
    pub actions: Option<Node>,
    pub dismiss_label: Option<UiText>,
    pub on_dismiss: Option<Rc<dyn Fn()>>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct StackOptions {
    pub detached: bool,
    pub in_column: bool,
    pub last_attachment: bool,
}

pub fn composer_banner_stack(
    items: impl Fn() -> Vec<Shared<ComposerBannerStackItem>> + 'static,
    options: StackOptions,
) -> impl IntoElement {
    let ordered = computed(move || {
        let items = items();
        [
            ComposerBannerGroup::Environment,
            ComposerBannerGroup::Attention,
        ]
        .into_iter()
        .flat_map(|group| {
            items
                .iter()
                .filter(move |item| item.group == group)
                .cloned()
        })
        .collect::<Vec<_>>()
    });
    let count = computed(move || ordered.with(Vec::len));
    each(
        move || ordered.get(),
        |item| item.id.clone(),
        move |item, index| {
            dynamic(move || {
                let item = item.get();
                let index = index.get();
                let last = index + 1 == count.get();
                untracked(move || {
                    let card = notice_card(item, options.detached, index > 0);
                    // starting: has no NSH meaning; no continuous animation is introduced.
                    let card = view().app_class(tw("transition-opacity duration-150 ease-out motion-reduce:transition-none")).child(card);
                    if options.detached {
                        card.into_element()
                    } else {
                        banner::attachment(
                            banner::AttachmentProps {
                                in_column: options.in_column,
                                last: options.last_attachment && last,
                            },
                            card,
                        )
                        .into_element()
                    }
                })
            })
        },
    )
}

fn notice_card(
    item: Shared<ComposerBannerStackItem>,
    detached: bool,
    joined: bool,
) -> impl IntoElement {
    let width = signal(0.0_f32);
    let item_id = SharedString::from(item.id.clone());
    view().test_id(&item_id)
        .on_layout(move |bounds: &Bounds<Points>| width.set((bounds.size.width.0 - 8.0).max(0.0)))
        .child(banner::root(banner::Props {
            surface: banner::SurfaceProps { variant: item.variant, detached, joined: joined && !detached },
            density: banner::Density::Comfortable,
            role: if matches!(item.variant, banner::Variant::Error | banner::Variant::Warning) { AccessibilityRole::Alert } else { AccessibilityRole::None },
            ..Default::default()
        }, move |context| {
            let row_item = item.clone();
            view().child(banner::row(context, banner::Layout::WrapActions, move |row| {
                let icon = if let Some(custom) = &row_item.custom_icon {
                    banner::icon(row, custom()).into_element()
                } else { banner::lucide_icon(row, row_item.icon).into_element() };
                let title = row_item.title.clone();
                let description = row_item.description.clone();
                let title_label = details_label(&title, true);
                let description_label = details_label(&title, false);
                let content = view().app_class(tw("flex min-w-0 grow items-center gap-1 whitespace-nowrap"))
                    .child(notice_text(title, NoticeTextStyle::Title, width, title_label))
                    .child(description.map(|description| notice_text(description, NoticeTextStyle::Description, width, description_label)));
                let has_actions = row_item.actions.is_some() || row_item.on_dismiss.is_some();
                let actions = has_actions.then(|| {
                    let dismissal = row_item.on_dismiss.clone().map(|dismiss| banner::dismiss(
                        row_item.dismiss_label.clone().unwrap_or_else(|| "Dismiss warning".into()), || false, move || dismiss(),
                    ));
                    banner::actions(row, view().app_class(tw("flex min-w-14 items-center justify-end gap-1 sm:min-w-12"))
                        .child(row_item.actions.as_ref().map(|actions| actions()))
                        .child(dismissal)).into_element()
                });
                banner::RowSlots {
                    icon: Some(view().app_class(tw("self-start h-7 sm:h-6")).child(icon).into_element()),
                    content: Some(banner::content(row, content).into_element()),
                    actions,
                }
            })).child(item.children.as_ref().map(|children| banner::children(context, |_| children())))
        }))
}

fn details_label(title: &NoticeContent, full_title: bool) -> UiText {
    if title.rich.is_some() {
        return if full_title {
            "Show title details".into()
        } else {
            "Show notice details".into()
        };
    }
    let title = title.text.resolve();
    UiText::content(if full_title {
        tr(
            "Show full title: {title}",
            &[("title", Value::from(title.to_string()))],
        )
    } else {
        tr(
            "Show details: {title}",
            &[("title", Value::from(title.to_string()))],
        )
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeTextStyle {
    Title,
    Description,
}

#[derive(Default)]
struct Overflow {
    content: Option<SharedString>,
    shown_at: Option<f32>,
}

fn details_at_width(
    shown_at: Option<f32>,
    overflowing: bool,
    width: f32,
    in_banner: bool,
) -> Option<f32> {
    if overflowing {
        Some(shown_at.unwrap_or(width))
    } else if in_banner && shown_at.is_some_and(|shown| width <= shown) {
        shown_at
    } else {
        None
    }
}

fn collapse_whitespace(value: &str) -> String {
    let mut out = String::new();
    let mut space = false;
    for ch in value.chars() {
        if matches!(ch, ' ' | '\t' | '\n' | '\r' | '\u{c}') {
            space = !out.is_empty();
        } else {
            if space {
                out.push(' ');
            }
            out.push(ch);
            space = false;
        }
    }
    out
}

pub fn notice_text(
    content: NoticeContent,
    style: NoticeTextStyle,
    banner_width: Signal<f32>,
    details_label: UiText,
) -> impl IntoElement {
    let width = signal(0.0_f32);
    let details_width = signal(0.0_f32);
    let value = content.text.clone();
    let resolved = computed(move || value.resolve());
    let single_line = computed(move || collapse_whitespace(&resolved.get()).into());
    let measure = text_measurer();
    let natural_width = computed(move || {
        let current_tokens = tokens();
        let family = current_tokens
            .font(nsh_core::element::FONT_SANS)
            .map_or(crate::theme::INTER.family, |value| value.as_ref());
        let font = format!(
            "{} 12px {}",
            if style == NoticeTextStyle::Title {
                500
            } else {
                400
            },
            family
        );
        single_line.with(|value: &SharedString| measure(&font, value).0)
    });
    let overflow = stored(Overflow::default());
    let show_details = computed(move || {
        let content = resolved.get();
        let container = banner_width.get();
        let hidden = style == NoticeTextStyle::Description && container > 0.0 && container < 400.0;
        let recovering = overflow.with(|state| state.shown_at.is_some());
        let recovered = if recovering && details_width.get() > 0.0 {
            details_width.get() + 4.0
        } else {
            0.0
        };
        let overflowing = hidden || natural_width.get() > width.get() + recovered + 0.001;
        overflow.with(|state| {
            if state.content.as_ref() != Some(&content) {
                state.content = Some(content);
                state.shown_at = None;
            }
            state.shown_at = details_at_width(
                state.shown_at,
                overflowing,
                if container > 0.0 {
                    container
                } else {
                    width.get()
                },
                container > 0.0,
            );
            state.shown_at.is_some()
        })
    });
    // NSH has no DOM Range/descendant traversal. Plain text uses its native font measurer;
    // rich slots measure their supplied textual equivalent, not positioned touch-hit layers.
    let line = if content.rich.is_some() {
        view().child(content.element()).into_element()
    } else {
        text(move || single_line.get())
            .number_of_lines(1_u32)
            .into_element()
    };
    // A native flex view replaces the source contents fragment so the details button shares layout.
    view()
        // Native flex defaults to shrink=0; the source spans inherit CSS shrink=1.
        .flex_shrink(1.0)
        .app_class(move || {
            Some(tw(
                if style == NoticeTextStyle::Title
                    || (banner_width.get() > 0.0 && banner_width.get() < 400.0)
                {
                    "flex min-w-0 items-center gap-1"
                } else {
                    "flex w-0 min-w-0 grow items-center gap-1"
                },
            ))
        })
        .child(
            view()
                .flex_shrink(1.0)
                .app_class(move || {
                    Some(tw(&cn([
                        Some(if style == NoticeTextStyle::Title {
                            "min-w-0 truncate font-medium leading-7 sm:leading-6"
                        } else {
                            "min-w-0 grow truncate text-muted-foreground"
                        }),
                        (style == NoticeTextStyle::Description
                            && banner_width.get() > 0.0
                            && banner_width.get() < 400.0)
                            .then_some("hidden"),
                    ])))
                })
                .on_layout(move |bounds: &Bounds<Points>| width.set(bounds.size.width.0))
                .child(line),
        )
        .child(dynamic(move || {
            show_details.get().then(|| {
                untracked(|| {
                    let handle = popover_create_handle();
                    let pending = stored(None::<Spawned<()>>);
                    let stay = move || {
                        if let Some(task) = pending.replace(None) {
                            task.cancel();
                        }
                    };
                    let leave = move || {
                        stay();
                        pending.replace(Some(set_timeout(Duration::from_millis(300), move || {
                            handle.set_open(false)
                        })));
                    };
                    let popup_content = content.clone();
                    let trigger = button(
                        ButtonContent::Icon {
                            icon: Icon::Info,
                            label: details_label.resolve().to_string(),
                        },
                        ButtonVariant::GhostMuted,
                        ButtonSize::IconXs,
                        || false,
                        move || handle.set_open(true),
                    );
                    // The details region owns and cancels its timers when removed.
                    view()
                        .app_class(tw("flex-none"))
                        .on_layout(move |bounds: &Bounds<Points>| {
                            details_width.set(bounds.size.width.0)
                        })
                        .on_mouse_enter(move |_: &MouseEvent| {
                            stay();
                            handle.set_open(true);
                        })
                        .on_mouse_leave(move |_: &MouseEvent| leave())
                        .child(popover(
                            handle,
                            PopoverOptions {
                                tooltip_style: true,
                                side: Placement::Top,
                                ..Default::default()
                            },
                            trigger,
                            move || {
                                view()
                                    .test_id("notice-details-content")
                                    // Popover has no label slot (popover_title draws a visible heading).
                                    .role(AccessibilityRole::Group)
                                    .label(move || crate::i18n::ts("Notice details"))
                                    .max_w(move || {
                                        px(480.0_f32.min((window().width.0 - 32.0).max(0.0)))
                                    })
                                    .on_mouse_enter(move |_: &MouseEvent| stay())
                                    .on_mouse_leave(move |_: &MouseEvent| leave())
                                    .child(banner::scroll(popup_content.element()))
                                    .into_element()
                            },
                        ))
                        .into_element()
                })
            })
        }))
}

pub const CHATGPT_USAGE_URL: &str = "https://chatgpt.com/#settings/Usage";
pub const CHATGPT_WORKSPACE_ADMIN_REQUEST: &str = "I've reached the limit for using my ChatGPT plan in T3 Code. Could you increase our workspace's usage limits so I can continue?\n\nGo to admin.openai.com → Workspace → Usage limits. Thank you!";

pub fn reset_credit_outcome_text(outcome: &ProviderConsumeResetCreditOutcome) -> String {
    match outcome {
        ProviderConsumeResetCreditOutcome::Reset => t("Reset applied. Your windows have cleared."),
        ProviderConsumeResetCreditOutcome::NothingToReset => t("Nothing to reset right now."),
        ProviderConsumeResetCreditOutcome::NoCredit => t("No reset credit left."),
        ProviderConsumeResetCreditOutcome::AlreadyRedeemed => {
            t("That credit was already redeemed.")
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PendingResetCredit {
    pub choice: ResetCreditChoice,
    pub target: ResetCreditTarget,
    pub binding: SessionBoundAction<ResetCreditTarget>,
}

pub fn reset_credit_confirm_dialog(
    pending: Signal<Option<PendingResetCredit>>,
    busy: Signal<bool>,
    on_confirm: Rc<dyn Fn(PendingResetCredit)>,
) -> AnyElement {
    let open = signal(false);
    effect(move || {
        let has_pending = pending.with(Option::is_some);
        if open.get_untracked() != has_pending {
            open.set(has_pending);
        }
    });
    effect(move || {
        if !open.get() && pending.with_untracked(Option::is_some) {
            pending.set(None);
        }
    });
    alert_dialog(open, move |state| {
        let on_confirm = on_confirm.clone();
        alert_dialog_popup(state, Default::default(), move || {
            let heading = alert_dialog_title(state, || UiText::from("Use a reset credit?"));
            let description = alert_dialog_description(state, move || {
                UiText::content(pending.with(|item| {
                    item.as_ref()
                        .map(|item| item.choice.confirm_description.clone())
                        .unwrap_or_default()
                }))
            });
            let cancel = alert_dialog_close(
                state,
                ButtonContent::Label(t("Cancel")),
                ButtonVariant::Outline,
                ButtonSize::Default,
                || false,
            );
            let on_confirm = on_confirm.clone();
            let accept = alert_dialog_action(
                state,
                ButtonContent::Label(t("Use credit")),
                ActionVariant::Default,
                ButtonSize::Default,
                move || busy.get(),
                move || {
                    if busy.get_untracked() {
                        return;
                    }
                    if let Some(item) = pending.get_untracked() {
                        state.close();
                        pending.set(None);
                        on_confirm(item);
                    }
                },
            );
            view()
                .child(alert_dialog_header(
                    state,
                    view().child(heading).child(description),
                ))
                .child(alert_dialog_footer(
                    state,
                    FooterVariant::Default,
                    view()
                        .app_class(tw("flex flex-row gap-2"))
                        .child(cancel)
                        .child(accept),
                ))
        })
    })
    .into_element()
}

pub fn format_upcoming_timestamp(iso: &str, now_ms: i64, format: &TimestampFormat) -> String {
    use t3_client::view_logic::session::timestamps::resolve_hour12;
    use t3_i18n::{DateFormat, TimeZone, format::civil};

    let Some(target) = t3_client::time::epoch_ms(iso) else {
        return iso.to_owned();
    };
    let locale = locale_settings();
    let zone = TimeZone::Iana(locale.time_zone.as_str().to_owned());
    let hour12 = resolve_hour12(format, locale.hour_cycle.twelve_hour());
    let fmts = formats();
    let today = civil(now_ms, &zone).day;
    let day = civil(target, &zone).day;
    let time = fmts.date(DateFormat::TimeHm, target, &zone, Some(hour12));
    match day.index - today.index {
        0 => tr("at {time}", &[("time", Value::Text(time))]),
        1 => tr("tomorrow at {time}", &[("time", Value::Text(time))]),
        _ => {
            let style = if today.year == day.year {
                DateFormat::MonthDayNumeric
            } else {
                DateFormat::MonthDayYearNumeric
            };
            let date = fmts.date(style, target, &zone, None);
            tr(
                "{date} at {time}",
                &[("date", Value::Text(date)), ("time", Value::Text(time))],
            )
        }
    }
}

#[derive(Clone)]
pub struct UsageLimitRecoveryCallbacks {
    pub on_toggle_auto_resume: Rc<dyn Fn()>,
    pub on_toggle_snooze: Rc<dyn Fn()>,
    pub on_open_chatgpt_usage: Rc<dyn Fn()>,
    pub on_copy_admin_request: Rc<dyn Fn()>,
    pub on_redeem_choice: Rc<dyn Fn(ResetCreditChoice)>,
}

pub fn usage_limit_recovery_banner_item(
    state: UsageLimitRecoveryState,
    now_ms: i64,
    timestamp_format: &TimestampFormat,
    saving: Signal<bool>,
    redeeming: Signal<bool>,
    redeem_status: Option<(bool, String)>,
    callbacks: UsageLimitRecoveryCallbacks,
) -> ComposerBannerStackItem {
    let reset_description = match &state.display_at {
        Some(display_at) => {
            let when = format_upcoming_timestamp(display_at, now_ms, timestamp_format);
            if state.resumes {
                UiText::content(tr("Resumes {when}", &[("when", Value::Text(when))]))
            } else {
                UiText::content(tr("Resets {when}", &[("when", Value::Text(when))]))
            }
        }
        None => UiText::from("Reset time unavailable; retry manually"),
    };
    let description = if state.is_workspace_limit {
        UiText::from(
            "You've reached your workspace's limit for using your ChatGPT plan in other apps.",
        )
    } else {
        reset_description
    };
    let has_actions = state.can_schedule
        || state.is_chatgpt
        || state.reset_credits.iter().any(|c| c.available_count > 0);
    let action_state = state.clone();
    let actions: Option<Node> = has_actions.then(move || {
        let state = action_state.clone();
        let callbacks = callbacks.clone();
        Rc::new(move || {
            let state = state.clone();
            let callbacks = callbacks.clone();
            crate::screens::settings::shell::region(
                move || (saving.get(), redeeming.get()),
                move |(is_saving, is_redeeming)| {
                    let mut row = view().app_class(tw("flex flex-wrap items-center gap-1.5"));
                    if state.can_schedule {
                        let on_resume = callbacks.on_toggle_auto_resume.clone();
                        let resumes = state.resumes;
                        let resume_label = if is_saving {
                            t("Saving…")
                        } else if resumes {
                            t("Cancel auto-resume")
                        } else {
                            t("Resume at reset")
                        };
                        row = row.child(button(
                            ButtonContent::Label(resume_label),
                            ButtonVariant::Ghost,
                            ButtonSize::Xs,
                            move || saving.get(),
                            move || on_resume(),
                        ));
                        let on_snooze = callbacks.on_toggle_snooze.clone();
                        let snoozed = state.snoozed;
                        let reset_passed = state.reset_passed;
                        let snooze_label = if is_saving {
                            t("Saving…")
                        } else if snoozed {
                            t("Wake now")
                        } else {
                            t("Snooze until reset")
                        };
                        row = row.child(button(
                            ButtonContent::Label(snooze_label),
                            ButtonVariant::Ghost,
                            ButtonSize::Xs,
                            move || saving.get() || (!snoozed && reset_passed),
                            move || on_snooze(),
                        ));
                    }
                    for choice in state.reset_credits.iter().filter(|c| c.available_count > 0) {
                        let choice = choice.clone();
                        let on_redeem = callbacks.on_redeem_choice.clone();
                        let can_redeem = state.can_redeem_credit;
                        let label = if is_redeeming {
                            t("Using…")
                        } else if choice.action_label == "Use" {
                            t("Use")
                        } else {
                            t("Use reset")
                        };
                        row = row.child(button(
                            ButtonContent::Label(label),
                            ButtonVariant::Outline,
                            ButtonSize::Xs,
                            move || redeeming.get() || !can_redeem,
                            move || on_redeem(choice.clone()),
                        ));
                    }
                    if state.is_chatgpt {
                        if state.is_workspace_limit {
                            let on_copy = callbacks.on_copy_admin_request.clone();
                            row = row.child(button(
                                ButtonContent::Label(t("Copy request for admin")),
                                ButtonVariant::Ghost,
                                ButtonSize::Xs,
                                || false,
                                move || on_copy(),
                            ));
                        } else {
                            let on_open = callbacks.on_open_chatgpt_usage.clone();
                            row = row.child(button(
                                ButtonContent::Label(t("Manage usage")),
                                ButtonVariant::Ghost,
                                ButtonSize::Xs,
                                || false,
                                move || on_open(),
                            ));
                        }
                    }
                    row.into_element()
                },
            )
            .into_element()
        }) as Node
    });
    let children: Option<Node> = redeem_status.map(|(is_error, message)| {
        Rc::new(move || {
            let class = if is_error {
                tw("pt-1 text-xs text-destructive")
            } else {
                tw("pt-1 text-xs text-muted-foreground")
            };
            text(message.clone())
                .role(if is_error {
                    AccessibilityRole::Alert
                } else {
                    AccessibilityRole::None
                })
                .app_class(class)
                .into_element()
        }) as Node
    });
    ComposerBannerStackItem {
        id: format!("usage-limit-recovery:{}", state.run_id.0),
        variant: banner::Variant::Warning,
        group: ComposerBannerGroup::Environment,
        icon: Icon::Gauge,
        custom_icon: None,
        title: NoticeContent::from(if state.is_chatgpt {
            UiText::from("ChatGPT usage limit reached")
        } else {
            UiText::from("Usage limit reached")
        }),
        description: Some(NoticeContent::from(description)),
        children,
        actions,
        dismiss_label: None,
        on_dismiss: None,
    }
}

/// ChatGptSharingControl.tsx `speedNotice`.
pub const CHATGPT_SPEED_NOTICE: &str = "Fast and Ultrafast are unavailable with this ChatGPT connection. Use an existing Codex CLI login for speed options your account supports.";

/// Port of ChatGptSharingControl.tsx: shown under the model picker while the active instance
/// signs in through a shared ChatGPT plan. The OpenAI mark is not in the Rust icon set, so the
/// label stands alone. "Manage usage" is ChatGptUsageButton.tsx and opens only the fixed URL.
pub fn chatgpt_sharing_control(
    provider: Option<&t3_contracts::server::ServerProvider>,
    open: Rc<dyn Fn(&str)>,
) -> Option<AnyElement> {
    use crate::ui::icon::icon_with_class;
    use crate::ui::tooltip::{TooltipOptions, tooltip, tooltip_create_handle, tooltip_popup};
    if !t3_client::services::providers::chatgpt::uses_chatgpt_sharing(provider) {
        return None;
    }
    let plan = view()
        .app_class(tw("flex items-center gap-2 rounded-sm text-xs text-muted-foreground focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring"))
        .focusable(true)
        .label(t("Using ChatGPT plan"))
        .accessibility_description(t(CHATGPT_SPEED_NOTICE))
        .tooltip(tooltip(
            tooltip_create_handle(),
            TooltipOptions {
                side: Placement::Top,
                ..Default::default()
            },
            tooltip_popup(Default::default(), text(t(CHATGPT_SPEED_NOTICE))),
        ))
        .child(text(t("Using ChatGPT plan")));
    let manage = button(
        ButtonContent::Custom {
            label: t("Manage usage"),
            child: view()
                .app_class(tw("flex flex-row items-center gap-1.5"))
                .child(text(t("Manage usage")))
                .child(icon_with_class(Icon::ExternalLink, "size-3.5"))
                .into_element(),
        },
        ButtonVariant::GhostMuted,
        ButtonSize::Xs,
        || false,
        move || open(CHATGPT_USAGE_URL),
    );
    Some(
        view()
            .test_id("chatgpt-sharing-control")
            .app_class(tw(
                "flex items-center justify-between gap-4 border-t px-3 py-2",
            ))
            .child(plan)
            .child(manage)
            .into_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn details_remain_until_the_banner_grows_but_content_changes_reset_them() {
        assert_eq!(details_at_width(None, true, 300.0, true), Some(300.0));
        assert_eq!(
            details_at_width(Some(300.0), false, 300.0, true),
            Some(300.0)
        );
        assert_eq!(
            details_at_width(Some(300.0), false, 299.0, true),
            Some(300.0)
        );
        assert_eq!(details_at_width(Some(300.0), false, 301.0, true), None);
        assert_eq!(details_at_width(Some(300.0), false, 300.0, false), None);
        assert_eq!(details_at_width(None, false, 300.0, true), None);
    }
}
