//! DiffPanel.tsx's comparison target combobox over the worktree's local and remote refs.

use std::rc::Rc;

use futures::future::{AbortHandle, Abortable};
use nsh_core::prelude::*;
use t3_client::workspace::diff_panel::{BaseRefChoice, BaseRefTarget, DiffPanelSnapshot};

use super::{DiffPanelRuntime, run};
use crate::{
    i18n::{Value, t, tr},
    runtime::{Shared, tasks::TaskOwner},
    theme::tw,
    ui::{
        icon::{Icon, icon_with_class},
        switch::{self, ControlState, SwitchSize},
        tooltip::{TooltipOptions, tooltip, tooltip_create_handle},
    },
};

type SelectBase = Rc<dyn Fn(&BaseRefTarget, Option<&str>, bool)>;
type RefChoices = (BaseRefTarget, Result<Vec<BaseRefChoice>, String>);

pub(super) fn comparison_refs(
    runtime: DiffPanelRuntime,
    snapshot: Signal<Option<Shared<DiffPanelSnapshot>>>,
) -> impl IntoElement {
    let comparison = computed(move || snapshot.with(|s| s.as_ref()?.comparison.clone()));
    let available = computed(move || comparison.with(Option::is_some));
    dynamic(move || {
        available.get().then(|| {
            let runtime = runtime.clone();
            untracked(|| comparison_picker(runtime, snapshot, comparison))
        })
    })
}

fn comparison_picker(
    runtime: DiffPanelRuntime,
    snapshot: Signal<Option<Shared<DiffPanelSnapshot>>>,
    comparison: Memo<Option<(String, Option<String>)>>,
) -> impl IntoElement {
    let open = signal(false);
    let query = signal(String::new());
    let choices = signal(None::<RefChoices>);
    let target = computed(move || snapshot.with(|s| s.as_ref()?.base_refs.clone()));
    let selected = computed(move || snapshot.with(|s| s.as_ref()?.resolved.base_ref.clone()));
    let search = element_ref();
    let tasks = TaskOwner::here();
    let previous = stored(None::<AbortHandle>);
    let reads = runtime.0.clone();
    effect(move || {
        if let Some(previous) = previous.replace(None) {
            previous.abort();
        }
        if !open.get() {
            query.set(String::new());
            return;
        }
        let Some(target) = target.get() else { return };
        let request = reads.base_refs(target.clone(), query.get());
        choices.set(None);
        let (abort, registration) = AbortHandle::new_pair();
        previous.replace(Some(abort));
        tasks.spawn(async move {
            if let Ok(result) = Abortable::new(request, registration).await {
                choices.set(Some((target, result.map_err(|error| error.to_string()))));
            }
        });
    });
    let select: SelectBase = Rc::new(move |target, base, close| {
        run(tasks, runtime.0.select_base_ref(target, base));
        if close {
            open.set(false);
        }
    });
    let head = move || {
        comparison.with(|value| {
            value
                .as_ref()
                .map(|(head, _)| head.clone())
                .unwrap_or_default()
        })
    };
    let base = move || {
        comparison.with(|value| {
            value
                .as_ref()
                .and_then(|(_, base)| base.clone())
                .unwrap_or_else(|| t("Automatic"))
        })
    };
    let submit = select.clone();
    view()
        .app_class(tw("flex flex-row min-w-0 items-center gap-2 overflow-hidden text-xs text-muted-foreground"))
        .child(
            view()
                .tooltip(tooltip(
                    tooltip_create_handle(),
                    TooltipOptions::default(),
                    text(move || format!("{} → {}", head(), base())),
                ))
                .accessible(true)
                .label(move || SharedString::from(tr("Comparing {head} against {base}", &[
                    ("head", Value::Text(head())), ("base", Value::Text(base())),
                ])))
                .app_class(tw("flex flex-row min-w-0 items-center gap-2 overflow-hidden"))
                .child(text(head).app_class(tw("min-w-0 max-w-48 truncate")))
                .child(icon_with_class(Icon::ArrowRight, "size-3.5 shrink-0 opacity-70")),
        )
        .child(nsh_base::popover()
            .open(move || Some(open.get()))
            .on_open_change(move |event: &nsh_base::PopoverEvent| {
                if let nsh_base::PopoverEvent::OpenChange(next, _) = event {
                    open.set(*next);
                }
            })
            .on_open(move || search.focus())
            .placement(Placement::Bottom)
            .align(Align::Start)
            .offset(px(4.0))
            .popup_class(tw("z-[130]"))
            .trigger(nsh_base::button()
                .test_id("diff-base-ref")
                .disabled(move || target.with(Option::is_none))
                .accessibility_label(move || Some(SharedString::from(tr(
                    "Change comparison target. Currently {base}",
                    &[("base", Value::Text(base()))],
                ))))
                .app_class(tw("flex flex-row h-6 min-w-0 max-w-48 items-center gap-1 rounded-md px-2 hover:bg-accent"))
                .child(text(base).app_class(tw("min-w-0 truncate")))
                .child(icon_with_class(Icon::ChevronDown, "size-3.5 shrink-0 opacity-70")))
            .child(view()
                .test_id("diff-base-ref-choices")
                .app_class(tw("flex flex-col w-72 max-w-full rounded-lg border border-border bg-popover p-2 text-popover-foreground shadow-md"))
                .child(crate::ui::input::editable_input()
                    .element_ref(&search)
                    .test_id("diff-base-ref-search")
                    .value(move || query.get())
                    .on_change(move |value: &str| query.set(value.to_owned()))
                    .on_submit(move |_: &str| {
                        if query.with_untracked(|value| value.trim().is_empty()) {
                            if let Some(target) = target.get_untracked() {
                                submit(&target, None, true);
                            }
                        } else if let Some((target, Ok(refs))) = choices.get_untracked()
                            && let Some(choice) = refs.first()
                        {
                            submit(&target, choice_value(choice, selected.get_untracked().as_deref()), true);
                        }
                    })
                    .submit_behavior(SubmitBehavior::Submit)
                    .placeholder(move || t("Search refs..."))
                    .label(move || t("Search refs..."))
                    .auto_correct(false)
                    .app_class(tw("h-8 w-full border-b border-border px-2 text-sm")))
                .child(view()
                    .app_class(tw("flex flex-row justify-between px-2 py-1 text-2xs text-muted-foreground"))
                    .child(text(t("Branch")))
                    .child(text(t("Remote"))))
                .child(scroll().app_class(tw("max-h-64 min-h-0")).child(dynamic(move || {
                    let select = select.clone();
                    let selected = selected.get();
                    let automatic = query.with(|value| value.trim().is_empty());
                    let current = target.get();
                    let refs = choices.get().filter(|(target, _)| Some(target) == current.as_ref());
                    let status = match refs.as_ref().map(|(_, choices)| choices) {
                        None => Some(t("Loading refs...")),
                        Some(Ok(choices)) if choices.is_empty() && !automatic => Some(t("No matching refs.")),
                        Some(Err(error)) => Some(error.clone()),
                        _ => None,
                    };
                    let automatic_row = current.filter(|_| automatic).map(|target| {
                        let select = select.clone();
                        choice_button(t("Automatic"), selected.is_none(), move || select(&target, None, true))
                    });
                    let rows = refs.into_iter().flat_map(|(target, refs)| {
                        let select = select.clone();
                        refs.unwrap_or_default().into_iter().map(move |choice| (target.clone(), choice, select.clone()))
                    })
                        .map(|(target, choice, select)| comparison_row(target, choice, selected.as_deref(), select))
                        .collect::<Vec<_>>();
                    view().flex_col()
                        .child(automatic_row)
                        .child(rows)
                        .child(status.map(|status| text(status).app_class(tw("px-2 py-1 text-xs text-muted-foreground"))))
                })))))
}

fn choice_value<'a>(choice: &'a BaseRefChoice, selected: Option<&str>) -> Option<&'a str> {
    let remote = choice.remote.as_deref();
    if selected.is_some() && selected == remote {
        remote
    } else {
        choice.local.as_deref().or(remote)
    }
}

fn choice_button(label: String, checked: bool, press: impl Fn() + 'static) -> impl IntoElement {
    nsh_base::button()
        .accessibility_label(SharedString::from(label.clone()))
        .app_class(tw(if checked {
            "flex flex-row h-7 min-w-0 flex-1 items-center gap-2 rounded-md bg-accent px-2 text-xs"
        } else {
            "flex flex-row h-7 min-w-0 flex-1 items-center gap-2 rounded-md px-2 text-xs hover:bg-accent"
        }))
        .on_press(press)
        .child(view().app_class(tw("w-4 shrink-0")).child(
            checked.then(|| icon_with_class(Icon::Check, "size-3")),
        ))
        .child(text(label).app_class(tw("truncate")))
}

fn comparison_row(
    target: BaseRefTarget,
    choice: BaseRefChoice,
    selected: Option<&str>,
    select: SelectBase,
) -> impl IntoElement {
    let value = choice_value(&choice, selected).map(str::to_owned);
    let label = choice
        .local
        .as_ref()
        .or(choice.remote.as_ref())
        .cloned()
        .unwrap_or_default();
    let uses_remote = choice
        .remote
        .as_deref()
        .is_some_and(|remote| Some(remote) == selected);
    let checked = selected.is_some() && value.as_deref() == selected;
    let pick = select.clone();
    let row_target = target.clone();
    view()
        .app_class(tw("flex flex-row items-center gap-1 pr-1"))
        .child(choice_button(label.clone(), checked, move || {
            pick(&row_target, value.as_deref(), true)
        }))
        .child(match (choice.local, choice.remote) {
            (Some(local), Some(remote)) => Some(
                switch::switch(
                    tr(
                        "Use remote version of {branch}",
                        &[("branch", Value::Text(label))],
                    ),
                    ControlState {
                        checked: Prop::new(uses_remote),
                        ..Default::default()
                    },
                    SwitchSize::Sm,
                    move |checked| {
                        select(&target, Some(if checked { &remote } else { &local }), false)
                    },
                )
                .into_element(),
            ),
            (None, Some(_)) => Some(
                view()
                    .accessible(true)
                    .label(t("Remote only"))
                    .child(icon_with_class(Icon::Check, "size-3 text-muted-foreground"))
                    .into_element(),
            ),
            _ => None,
        })
}
