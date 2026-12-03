//! Port of PullRequestChangeBreakdownStat.tsx: a pull request's diff stat, with a hover that
//! splits it into code, tests, mocks, generated files and docs. In lists the split is read on
//! the first pointer or focus intent, so rows nobody hovers cost the host nothing; a view of one
//! pull request reads it eagerly so it is ready before the hover.
use std::rc::Rc;

use futures::future::LocalBoxFuture;
use nsh_core::prelude::*;
use t3_client::types::EnvironmentId;
use t3_contracts::pull_request::{
    PullRequestChangeBreakdown, PullRequestChangeBreakdownCounts, PullRequestLineCount,
    PullRequestRef,
};

use crate::{
    i18n::t,
    runtime::tasks::watch,
    theme::tw,
    ui::tooltip::{TooltipOptions, tooltip, tooltip_create_handle},
};

/// `pullRequests.changeBreakdown` for one pull request.
pub type BreakdownRead = Rc<
    dyn Fn(
        EnvironmentId,
        PullRequestRef,
    ) -> LocalBoxFuture<'static, Result<PullRequestChangeBreakdown, ()>>,
>;

const KIND_LABELS: [&str; 5] = ["Code", "Tests", "Mocks", "Generated", "Docs"];

/// `formatDiffCount`: `Intl.NumberFormat` in the locale.
fn count(value: u64) -> String {
    crate::i18n::formats().decimal(value as f64)
}

#[derive(Clone, PartialEq)]
enum Breakdown {
    Pending,
    Ready(Option<PullRequestChangeBreakdownCounts>),
    Failed,
}

/// One pull request's split, read at most once while this element lives.
#[derive(Clone, Copy)]
pub(super) struct BreakdownState {
    requested: Signal<bool>,
    result: Signal<Breakdown>,
}

impl BreakdownState {
    pub(super) fn new(
        read: BreakdownRead,
        environment: EnvironmentId,
        reference: PullRequestRef,
        eager: bool,
    ) -> Self {
        let state = Self {
            requested: signal(eager),
            result: signal(Breakdown::Pending),
        };
        // `requested` turns true once and never back, so this reads at most once.
        effect(move || {
            if !state.requested.get() {
                return;
            }
            let request = read(environment.clone(), reference.clone());
            watch(async move {
                let next = match request.await {
                    Ok(breakdown) => Breakdown::Ready(breakdown),
                    Err(()) => Breakdown::Failed,
                };
                let _ = state.result.try_set(next);
            });
        });
        state
    }

    fn request(self) {
        if !self.requested.get_untracked() {
            self.requested.set(true);
        }
    }
}

fn row(label: String, line: &PullRequestLineCount) -> [AnyElement; 3] {
    [
        text(label).into_element(),
        text(format!("+{}", count(line.additions)))
            .app_class(tw("text-right font-mono text-diff-addition-foreground"))
            .into_element(),
        text(format!("-{}", count(line.deletions)))
            .app_class(tw("text-right font-mono text-diff-deletion"))
            .into_element(),
    ]
}

/// `ChangeBreakdownGrid`: the kinds that changed, then the total.
fn grid(breakdown: &PullRequestChangeBreakdownCounts, total: &PullRequestLineCount) -> AnyElement {
    let kinds = [
        &breakdown.code,
        &breakdown.tests,
        &breakdown.mocks,
        &breakdown.generated,
        &breakdown.docs,
    ];
    let mut rows = view().app_class(tw("flex flex-col gap-1 py-0.5"));
    let line = |cells: [AnyElement; 3]| {
        let mut row = view().app_class(tw("flex flex-row items-baseline gap-4"));
        for cell in cells {
            row = row.child(cell);
        }
        row.into_element()
    };
    for (label, kind) in KIND_LABELS.iter().zip(kinds) {
        if kind.additions == 0 && kind.deletions == 0 {
            continue;
        }
        rows = rows.child(line(row(t(label), kind)));
    }
    rows.child(view().app_class(tw("h-px w-full bg-border")))
        .child(line(row(t("Total"), total)))
        .into_element()
}

/// `PullRequestChangeBreakdownStat`; nothing when the pull request changes no lines.
pub(super) fn change_breakdown_stat(
    state: BreakdownState,
    additions: u64,
    deletions: u64,
    class: &'static str,
) -> Option<AnyElement> {
    if additions == 0 && deletions == 0 {
        return None;
    }
    let total = PullRequestLineCount {
        additions,
        deletions,
    };
    let handle = tooltip_create_handle();
    // Nothing to show once the host answered without a split.
    effect(move || {
        handle.set_disabled(matches!(
            state.result.get(),
            Breakdown::Ready(None) | Breakdown::Failed
        ))
    });
    let popup = tooltip(
        handle,
        TooltipOptions {
            side: Placement::Bottom,
            ..Default::default()
        },
        dynamic(move || match state.result.get() {
            Breakdown::Ready(Some(breakdown)) => grid(&breakdown, &total),
            Breakdown::Pending => text(t("Loading breakdown")).into_element(),
            _ => view().into_element(),
        }),
    );
    let stat = view().app_class(tw(class)).child(
        view()
            .app_class(tw("flex flex-row items-baseline gap-1"))
            .child(
                text(format!("+{}", count(additions)))
                    .app_class(tw("text-diff-addition-foreground")),
            )
            .child(text(format!("-{}", count(deletions))).app_class(tw("text-diff-deletion"))),
    );
    // TooltipTrigger with the web's `onPointerEnter`/`onFocus` intents; a press (a phone's only
    // intent) reads the split too and shows it.
    let trigger = element_ref();
    trigger.on_focus_in(move || state.request());
    let label = format!("+{} -{}", count(additions), count(deletions));
    Some(
        view()
            .element_ref(&trigger)
            .app_class(tw("w-fit"))
            .tooltip(popup)
            .on_mouse_enter(move |_: &MouseEvent| state.request())
            .child(
                nsh_base::button()
                    .accessibility_label(label)
                    .on_press(move || {
                        state.request();
                        handle.set_open(true);
                    })
                    .child(stat),
            )
            .into_element(),
    )
}
