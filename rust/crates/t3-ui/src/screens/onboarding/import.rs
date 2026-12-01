//! Projects found in agent history on the computer being set up.
use std::{collections::BTreeSet, rc::Rc};

use futures::{StreamExt, lock::Mutex};
use nsh_core::prelude::*;
use t3_client::{
    ClientError,
    composition::first_run::{ImportSummary, OnboardingImport, ProjectScans},
    platform::Platform,
    types::{EnvironmentId, QueryState},
    view_logic::onboarding::{
        ImportSelection, group_onboarding_projects, onboarding_project_key,
        split_onboarding_project_path,
    },
};
use t3_contracts::agent_sessions::{AgentSessionProjectCandidate, AgentSessionScanResult};

use crate::{
    i18n::{Value, t, tr},
    runtime::{
        rt,
        tasks::{TaskOwner, watch},
    },
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        switch::{CheckboxVariant, ControlState, checkbox},
    },
};

pub(super) struct ImportStep<P: Platform + Clone + 'static> {
    pub scans: ProjectScans<P>,
    environment: EnvironmentId,
    scan: Signal<QueryState<Rc<AgentSessionScanResult>>>,
    project_roots: Memo<Vec<String>>,
    selection: Signal<Option<ImportSelection>>,
    selected: Memo<BTreeSet<String>>,
    can_import: Memo<bool>,
    busy: Signal<bool>,
    writer: TaskOwner,
    writes: Rc<Mutex<()>>,
}

impl<P: Platform + Clone + 'static> ImportStep<P> {
    pub fn mount(
        scans: ProjectScans<P>,
        environment: EnvironmentId,
        busy: Signal<bool>,
        writer: TaskOwner,
        writes: Rc<Mutex<()>>,
    ) -> Stored<Rc<Self>> {
        let scan = signal(scans.snapshot());
        let selection = signal(None);
        let runtime = rt();
        let project_roots = runtime.store.shell_state(environment.clone(), |state| {
            state
                .and_then(|state| state.snapshot.as_ref())
                .into_iter()
                .flat_map(|shell| &shell.projects)
                .filter(|project| project.archived_at.as_ref().is_none_or(Option::is_none))
                .map(|project| project.workspace_root.0.clone())
                .collect()
        });
        let can_import = computed({
            let scans = scans.clone();
            move || {
                runtime.environments();
                runtime.store.track_environments();
                scans.can_import()
            }
        });
        let selected = computed({
            let (scans, environment) = (scans.clone(), environment.clone());
            move || {
                project_roots.with(|_| ());
                let (Some(scan), Some(selection)) = (scan.get().value, selection.get()) else {
                    return BTreeSet::new();
                };
                scans
                    .selected(&scan.candidates, &selection)
                    .into_iter()
                    .map(|candidate| onboarding_project_key(&environment, &candidate.path.0))
                    .collect()
            }
        });
        let mut updates = scans.watch();
        watch(async move {
            while let Some(next) = updates.next().await {
                scan.set(next);
            }
        });
        watch({
            let (scans, writes) = (scans.clone(), writes.clone());
            async move {
                let _guard = writes.lock().await;
                selection.set(Some(scans.load_selection().await.unwrap_or_default()));
            }
        });
        stored(Rc::new(Self {
            scans,
            environment,
            scan,
            project_roots,
            selection,
            selected,
            can_import,
            busy,
            writer,
            writes,
        }))
    }

    pub fn label(&self) -> String {
        let selected = self.selected.get();
        let count = selected.len();
        if !self.can_import.get() || count == 0 {
            return t("Start");
        }
        self.project_roots.with(|_| ());
        let is_new = self.scans.new_project_filter();
        let new_count = self
            .scan
            .get()
            .value
            .iter()
            .flat_map(|scan| &scan.candidates)
            .filter(|candidate| selected.contains(&self.key(candidate)) && is_new(candidate))
            .count();
        match new_count {
            0 => t("Import threads and start"),
            1 => t("Import 1 project and start"),
            count => count_label("Import {count} projects and start", count),
        }
    }

    pub fn has_scan(&self) -> bool {
        self.scan.get_untracked().value.is_some()
    }

    pub fn has_selection(&self) -> bool {
        self.can_import.get() && self.selected.with(|keys| !keys.is_empty())
    }

    pub fn loading_selection(&self) -> bool {
        self.selection.with(Option::is_none)
    }

    pub fn waiting_for_picks(&self) -> bool {
        self.scan.with(|scan| scan.value.is_some()) && self.loading_selection()
    }

    pub fn prepare(&self) -> Result<Option<OnboardingImport<P>>, ClientError> {
        let Some(scan) = self.scan.get_untracked().value else {
            return Ok(None);
        };
        let keys = self.selected.get_untracked();
        if keys.is_empty() {
            return Ok(None);
        }
        let import = self.scans.bind(&scan, &keys)?;
        self.selection.set(Some(ImportSelection::new(
            &self.environment,
            &scan.candidates,
            keys,
            false,
        )));
        Ok(Some(import))
    }

    pub async fn save_picks(&self) {
        let _guard = self.writes.lock().await;
        let selection = self.selection.get_untracked();
        let _ = self.scans.save_selection(selection.as_ref()).await;
    }

    pub async fn clear_selection(&self) {
        let _guard = self.writes.lock().await;
        let _ = self.scans.save_selection(None).await;
    }

    fn key(&self, candidate: &AgentSessionProjectCandidate) -> String {
        onboarding_project_key(&self.environment, &candidate.path.0)
    }

    fn pick(&self, keys: BTreeSet<String>, opted_out: bool) {
        let Some(scan) = self.scan.get_untracked().value else {
            return;
        };
        let selection = ImportSelection::new(&self.environment, &scan.candidates, keys, opted_out);
        self.selection.set(Some(selection.clone()));
        let (scans, writes) = (self.scans.clone(), self.writes.clone());
        self.writer.spawn(async move {
            let _guard = writes.lock().await;
            let _ = scans.save_selection(Some(&selection)).await;
        });
    }

    fn toggle(&self, keys: &[String], checked: bool) {
        let mut selected = self.selected.get_untracked();
        if checked {
            selected.extend(keys.iter().cloned());
        } else {
            for key in keys {
                selected.remove(key);
            }
        }
        self.pick(selected, false);
    }
}

pub(super) fn section<P: Platform + Clone + 'static>(
    step: Stored<Rc<ImportStep<P>>>,
) -> AnyElement {
    let reviewing = signal(false);
    dynamic(move || {
        let scan = step.get().scan.get();
        let can_import = step.get().can_import.get();
        untracked(|| {
            let available = scan.value.as_ref().map_or(&[][..], |value| value.candidates.as_slice());
            let truncated = scan.value.as_ref().is_some_and(|value| value.truncated == Some(Some(true)));
            if available.is_empty() && scan.value.is_some() && !truncated && scan.error.is_none() {
                return view().into_element();
            }
            let mut content = view().app_class(tw("min-w-0"));
            if !available.is_empty() {
                content = content.child(selection_controls(step, available, reviewing, can_import));
            } else if scan.value.is_none() && scan.error.is_none() {
                content = content.child(text(t("Looking for projects in your Claude Code, Codex, and Pi history…"))
                    .app_class(tw("text-sm leading-10 text-muted-foreground")));
            }
            if truncated {
                content = content.child(text(t("Scan limit reached. Some projects or conversations may be missing."))
                    .app_class(tw("py-2 text-xs text-muted-foreground")));
            }
            if scan.error.is_some() {
                content = content.child(view().app_class(tw("flex flex-row items-center justify-between gap-3"))
                    .child(text(t("Could not check projects.")).role(AccessibilityRole::Alert)
                        .app_class(tw("text-sm text-muted-foreground")))
                    .child(button(ButtonContent::Label(t("Retry project scan")), ButtonVariant::GhostMuted, ButtonSize::Sm,
                        move || step.get().busy.get(), move || step.get().scans.refresh())));
            }
            view().app_class(tw("grid gap-x-10 border-b border-border/60 py-4 sm:grid-cols-[6rem_minmax(0,1fr)]"))
                .child(text(t("Projects")).role(AccessibilityRole::Header)
                    .app_class(tw("text-sm leading-10 text-muted-foreground")))
                .child(content).into_element()
        })
    }).into_element()
}

fn selection_controls<P: Platform + Clone + 'static>(
    step: Stored<Rc<ImportStep<P>>>,
    candidates: &[AgentSessionProjectCandidate],
    reviewing: Signal<bool>,
    can_import: bool,
) -> AnyElement {
    let candidates = stored(candidates.to_vec());
    let count = candidates.with(|candidates| candidates.len());
    let state = ControlState {
        checked: Prop::bind(move || {
            can_import && step.get().selected.with(|keys| !keys.is_empty())
        }),
        disabled: Prop::bind(move || {
            !can_import || step.get().busy.get() || step.get().loading_selection()
        }),
        ..Default::default()
    };
    let mut row = view()
        .app_class(tw("flex min-h-10 flex-row items-center gap-3 py-1"))
        .child(checkbox(
            t("Import projects and their threads"),
            state,
            CheckboxVariant::Default,
            move |checked| {
                let step = step.get();
                let keys = candidates.with(|candidates| {
                    let recent = step.scans.recent(candidates);
                    let default = if recent.is_empty() {
                        let is_new = step.scans.new_project_filter();
                        let fresh: Vec<_> = candidates.iter().filter(|c| is_new(c)).collect();
                        if fresh.is_empty() {
                            candidates.iter().collect()
                        } else {
                            fresh
                        }
                    } else {
                        recent
                    };
                    default
                        .into_iter()
                        .filter(|_| checked)
                        .map(|candidate| step.key(candidate))
                        .collect()
                });
                step.pick(keys, !checked);
            },
        ))
        .child(
            view()
                .app_class(tw("min-w-0 flex-1"))
                .child(
                    text(move || {
                        SharedString::from(
                            match if can_import {
                                step.get().selected.with(BTreeSet::len)
                            } else {
                                0
                            } {
                                0 => t("Import projects and their threads"),
                                1 => t("Import 1 project and its threads"),
                                count => {
                                    count_label("Import {count} projects and their threads", count)
                                }
                            },
                        )
                    })
                    .app_class(tw("text-sm font-medium")),
                )
                .child(
                    text(t("From your Claude Code, Codex, and Pi history"))
                        .app_class(tw("text-xs text-muted-foreground")),
                ),
        );
    if can_import {
        row = row.child(button(
            ButtonContent::Custom {
                label: t("Review projects"),
                child: text(move || {
                    SharedString::from(if reviewing.get() {
                        t("Hide")
                    } else {
                        count_label("Review all {count}", count)
                    })
                })
                .into_element(),
            },
            ButtonVariant::GhostMuted,
            ButtonSize::Xs,
            || false,
            move || reviewing.update(|open| *open = !*open),
        ));
    }
    view()
        .child(row)
        .child(dynamic(move || {
            (can_import && reviewing.get()).then(|| {
                untracked(|| candidates.with(|candidates| candidate_list(step, candidates)))
            })
        }))
        .child((!can_import).then(|| {
            text(t(
                "This connection cannot import projects or thread history.",
            ))
            .app_class(tw("py-1 text-xs text-muted-foreground"))
        }))
        .into_element()
}

fn candidate_list<P: Platform + Clone + 'static>(
    step: Stored<Rc<ImportStep<P>>>,
    candidates: &[AgentSessionProjectCandidate],
) -> AnyElement {
    let count = candidates.len();
    let keys: BTreeSet<_> = candidates
        .iter()
        .map(|candidate| step.get().key(candidate))
        .collect();
    let (repositories, other) = group_onboarding_projects(candidates, |a, b| {
        a.to_lowercase()
            .cmp(&b.to_lowercase())
            .then_with(|| a.cmp(b))
    });
    let mut list = view().app_class(tw("gap-0.5 pr-3"));
    for group in repositories {
        let [only] = group.candidates.as_slice() else {
            list = list.child(candidate_group(
                step,
                group.label,
                group.candidates,
                count_label("{count} threads", group.thread_count as usize),
            ));
            continue;
        };
        list = list.child(candidate_row(step, only, Some(&group.label)));
    }
    if !other.is_empty() {
        let detail = if other.len() == 1 {
            t("1 folder")
        } else {
            count_label("{count} folders", other.len())
        };
        list = list.child(candidate_group(step, t("Other folders"), other, detail));
    }
    let disabled = move || step.get().busy.get() || step.get().loading_selection();
    view()
        .app_class(tw("mt-2"))
        .child(
            view()
                .app_class(tw("flex flex-row items-center justify-between gap-3"))
                .child(
                    text(move || {
                        SharedString::from(tr(
                            "{selected} of {count} selected",
                            &[
                                (
                                    "selected",
                                    Value::Int(step.get().selected.with(BTreeSet::len) as i64),
                                ),
                                ("count", Value::Int(count as i64)),
                            ],
                        ))
                    })
                    .app_class(tw("text-xs text-muted-foreground")),
                )
                .child(
                    view()
                        .app_class(tw("flex flex-row items-center gap-1"))
                        .child(button(
                            ButtonContent::Label(t("Select all")),
                            ButtonVariant::GhostMuted,
                            ButtonSize::Xs,
                            move || disabled() || step.get().selected.with(BTreeSet::len) == count,
                            move || step.get().pick(keys.clone(), false),
                        ))
                        .child(button(
                            ButtonContent::Label(t("Select none")),
                            ButtonVariant::GhostMuted,
                            ButtonSize::Xs,
                            move || disabled() || step.get().selected.with(BTreeSet::is_empty),
                            move || step.get().pick(BTreeSet::new(), false),
                        )),
                ),
        )
        .child(scroll().app_class(tw("mt-1 max-h-80")).child(list))
        .into_element()
}

fn candidate_group<P: Platform + Clone + 'static>(
    step: Stored<Rc<ImportStep<P>>>,
    label: String,
    candidates: Vec<&AgentSessionProjectCandidate>,
    detail: String,
) -> AnyElement {
    let keys = candidates
        .iter()
        .map(|candidate| step.get().key(candidate))
        .collect();
    let mut rows = view().app_class(tw("pl-6"));
    for candidate in candidates {
        rows = rows.child(candidate_row(step, candidate, None));
    }
    view()
        .child(choice_row(
            step,
            keys,
            label.clone(),
            label,
            String::new(),
            detail,
        ))
        .child(rows)
        .into_element()
}

fn candidate_row<P: Platform + Clone + 'static>(
    step: Stored<Rc<ImportStep<P>>>,
    candidate: &AgentSessionProjectCandidate,
    label: Option<&str>,
) -> AnyElement {
    let (name, parent) = split_onboarding_project_path(&candidate.path.0);
    let (label, path) = label.map_or_else(
        || (name, parent),
        |label| (label.to_owned(), candidate.path.0.clone()),
    );
    choice_row(
        step,
        vec![step.get().key(candidate)],
        candidate.path.0.clone(),
        label,
        path,
        if candidate.thread_count == 1 {
            t("1 thread")
        } else {
            count_label("{count} threads", candidate.thread_count as usize)
        },
    )
}

fn choice_row<P: Platform + Clone + 'static>(
    step: Stored<Rc<ImportStep<P>>>,
    keys: Vec<String>,
    accessible: String,
    label: String,
    path: String,
    detail: String,
) -> AnyElement {
    let keys = stored(keys);
    let selected_count = move || {
        step.get().selected.with(|selected| {
            keys.with(|keys| keys.iter().filter(|key| selected.contains(*key)).count())
        })
    };
    view()
        .app_class(tw(
            "flex flex-row items-center gap-2.5 rounded-md px-2 py-1.5",
        ))
        .child(checkbox(
            accessible,
            ControlState {
                checked: Prop::bind(move || selected_count() == keys.with(|keys| keys.len())),
                mixed: Prop::bind(move || {
                    let count = selected_count();
                    count > 0 && count < keys.with(|keys| keys.len())
                }),
                disabled: Prop::bind(move || {
                    step.get().busy.get() || step.get().loading_selection()
                }),
                ..Default::default()
            },
            CheckboxVariant::Default,
            move |checked| step.get().toggle(&keys.get(), checked),
        ))
        .child(
            view()
                .app_class(tw("flex min-w-0 flex-1 flex-col"))
                .child(text(label).app_class(tw("truncate text-sm")))
                .child((!path.is_empty()).then(|| {
                    text(path).app_class(tw("truncate font-mono text-2xs text-muted-foreground"))
                })),
        )
        .child(text(detail).app_class(tw("shrink-0 text-xs text-muted-foreground")))
        .into_element()
}

pub(super) fn import_notice(summary: &ImportSummary, lost: bool) -> Option<(bool, String)> {
    if lost {
        return Some((true, t("Connection lost. The change may not have applied.")));
    }
    if summary.failed_projects > 0 || summary.skipped_count > 0 {
        return Some((true, t("Some thread history could not be imported.")));
    }
    match summary.imported_count {
        0 => None,
        1 => Some((false, t("Imported 1 thread"))),
        count => Some((
            false,
            count_label("Imported {count} threads", count as usize),
        )),
    }
}

fn count_label(key: &str, count: usize) -> String {
    tr(key, &[("count", Value::Int(count as i64))])
}
