//! Port of PullRequestChangeBreakdownStat.tsx: a pull request's diff stat, with a hover that
//! splits it into code, tests, mocks, generated files and docs. In lists the split is read on
//! the first pointer or focus intent, so rows nobody hovers cost the host nothing; a view of one
//! pull request reads it eagerly so it is ready before the hover.
//!
//! The web's query cache keeps one read per pull request for the whole screen; here a
//! [`BreakdownCache`] made above the list's rebuilds does that job.
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, VecDeque},
    rc::Rc,
};

use futures::future::LocalBoxFuture;
use nsh_core::prelude::*;
use t3_client::types::EnvironmentId;
use t3_contracts::pull_request::{
    PullRequestChangeBreakdown, PullRequestChangeBreakdownCounts, PullRequestLineCount,
    PullRequestRef,
};

use crate::{
    i18n::t,
    runtime::tasks::TaskOwner,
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

/// Reads on the wire at once; further hovers wait their turn, oldest first.
const MAX_IN_FLIGHT: usize = 4;

/// `formatDiffCount`: `Intl.NumberFormat` in the locale.
fn count(value: u64) -> String {
    crate::i18n::formats().decimal(value as f64)
}

#[derive(Clone, PartialEq)]
enum Breakdown {
    /// Not read yet, or waiting for its read.
    Pending,
    Ready(Option<PullRequestChangeBreakdownCounts>),
    Failed,
}

/// The environment and pull request a split belongs to.
type Key = (String, String);

fn key(environment: &EnvironmentId, reference: &PullRequestRef) -> Key {
    (
        environment.0.clone(),
        serde_json::to_string(reference).unwrap_or_default(),
    )
}

struct Read {
    key: Key,
    environment: EnvironmentId,
    reference: PullRequestRef,
}

struct Reads {
    read: BreakdownRead,
    owner: TaskOwner,
    waiting: RefCell<VecDeque<Read>>,
    in_flight: Cell<usize>,
    /// Bumped by [`BreakdownCache::clear`]; a reply from an earlier one is dropped.
    generation: Cell<u64>,
}

/// One screen's splits, each read at most once (until [`Self::clear`]) however often its rows
/// are rebuilt. Make it outside the `dynamic` that builds the rows: it owns the reads.
#[derive(Clone)]
pub(super) struct BreakdownCache {
    results: Signal<BTreeMap<Key, Breakdown>>,
    reads: Rc<Reads>,
}

impl BreakdownCache {
    pub(super) fn new(read: BreakdownRead) -> Self {
        Self {
            results: signal(BTreeMap::new()),
            reads: Rc::new(Reads {
                read,
                owner: TaskOwner::here(),
                waiting: RefCell::new(VecDeque::new()),
                in_flight: Cell::new(0),
                generation: Cell::new(0),
            }),
        }
    }

    /// The row for one pull request; `eager` reads it now instead of on the first intent.
    pub(super) fn state(
        &self,
        environment: EnvironmentId,
        reference: PullRequestRef,
        eager: bool,
    ) -> BreakdownState {
        let state = BreakdownState {
            cache: self.clone(),
            read: Rc::new(Read {
                key: key(&environment, &reference),
                environment,
                reference,
            }),
        };
        if eager {
            // After the build, not inside it.
            let eager = state.clone();
            effect(move || untracked(|| eager.request()));
        }
        state
    }

    /// Drops every split and waiting read, as the web's `refreshTrigger` on a list refresh.
    pub(super) fn clear(&self) {
        let reads = &self.reads;
        reads.generation.set(reads.generation.get() + 1);
        reads.waiting.borrow_mut().clear();
        let _ = self.results.try_set(BTreeMap::new());
    }

    fn request(&self, read: &Read) {
        let known = self
            .results
            .with_untracked(|results| results.contains_key(&read.key));
        if known {
            return;
        }
        self.results.update(|results| {
            results.insert(read.key.clone(), Breakdown::Pending);
        });
        self.reads.waiting.borrow_mut().push_back(Read {
            key: read.key.clone(),
            environment: read.environment.clone(),
            reference: read.reference.clone(),
        });
        self.pump();
    }

    /// Starts waiting reads while fewer than [`MAX_IN_FLIGHT`] are on the wire.
    fn pump(&self) {
        let reads = &self.reads;
        while reads.in_flight.get() < MAX_IN_FLIGHT {
            let Some(next) = reads.waiting.borrow_mut().pop_front() else {
                return;
            };
            reads.in_flight.set(reads.in_flight.get() + 1);
            let generation = reads.generation.get();
            let request = (reads.read)(next.environment, next.reference);
            let cache = self.clone();
            reads.owner.spawn(async move {
                let result = match request.await {
                    Ok(breakdown) => Breakdown::Ready(breakdown),
                    Err(()) => Breakdown::Failed,
                };
                let reads = &cache.reads;
                reads.in_flight.set(reads.in_flight.get() - 1);
                if reads.generation.get() == generation {
                    // The signal lives as long as this task: both belong to the cache's owner.
                    cache.results.update(|results| {
                        results.insert(next.key, result);
                    });
                }
                cache.pump();
            });
        }
    }
}

/// One pull request's split in a [`BreakdownCache`].
#[derive(Clone)]
pub(super) struct BreakdownState {
    cache: BreakdownCache,
    read: Rc<Read>,
}

impl BreakdownState {
    fn request(&self) {
        self.cache.request(&self.read);
    }

    fn result(&self) -> Breakdown {
        self.cache.results.with(|results| {
            results
                .get(&self.read.key)
                .cloned()
                .unwrap_or(Breakdown::Pending)
        })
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
    let disabled = state.clone();
    effect(move || {
        handle.set_disabled(matches!(
            disabled.result(),
            Breakdown::Ready(None) | Breakdown::Failed
        ))
    });
    let shown = state.clone();
    let popup = tooltip(
        handle,
        TooltipOptions {
            side: Placement::Bottom,
            ..Default::default()
        },
        dynamic(move || match shown.result() {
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
    let focused = state.clone();
    trigger.on_focus_in(move || focused.request());
    let hovered = state.clone();
    let label = format!("+{} -{}", count(additions), count(deletions));
    Some(
        view()
            .element_ref(&trigger)
            .app_class(tw("w-fit"))
            .tooltip(popup)
            .on_mouse_enter(move |_: &MouseEvent| hovered.request())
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
