//! Checkpoint actions shared by the timeline and its Diff surface.

use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use nsh_core::prelude::*;
use t3_client::{
    types::ThreadKey,
    workspace::diff_panel::{
        DiffPanelSnapshot,
        files::DiffLineStat,
        tree::{DiffFileTreeEntry, DiffTreeNode, GitStatus, diff_file_tree},
    },
};
use t3_contracts::{
    base_schemas::RunId,
    orchestration_v2::{OrchestrationV2CheckpointFileSummary, OrchestrationV2CheckpointFileTotals},
};

use super::{
    Action, PanelHost,
    diff::{DiffPanelRuntime, diff_stat_label, run},
};
use crate::{
    i18n::{Value, t, tr},
    keys::bindings::{Keybindings, Scope},
    runtime::{Shared, tasks::TaskOwner},
    screens::palette::palette_controller,
    state::nav::{Navigator, Route},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        icon::{Icon, icon_with_class},
        tooltip::{TooltipOptions, tooltip, tooltip_create_handle},
    },
};

type OpenTurnDiff = Rc<dyn Fn(RunId, &str)>;

#[derive(Clone)]
pub(crate) struct TimelineDiffLinks {
    open: OpenTurnDiff,
    expanded: Signal<BTreeSet<RunId>>,
}

impl TimelineDiffLinks {
    pub(crate) fn for_thread(key: ThreadKey) -> Option<Self> {
        let host = use_context::<PanelHost>()?;
        let runtime = use_context::<DiffPanelRuntime>()?;
        let owner = TaskOwner::here();
        if let Some((keys, nav)) = use_context::<Keybindings>().zip(use_context::<Navigator>()) {
            let key = key.clone();
            let route = Route::Thread(key.clone());
            let palette = palette_controller();
            keys.register(
                Scope {
                    when: Rc::new(move |_| !palette.is_open() && nav.top() == route),
                    ..Default::default()
                }
                .command("diff.toggle", move |event| {
                    event.claim();
                    host.apply(&key, Action::Toggle("diff".into()));
                    true
                }),
            );
        }
        Some(Self {
            open: Rc::new(move |turn, path| {
                run(owner, runtime.0.select_turn(&key, turn, path));
                host.apply(&key, Action::Open("diff".into()));
            }),
            expanded: signal(BTreeSet::new()),
        })
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct ChangedFiles {
    run: RunId,
    files: Vec<OrchestrationV2CheckpointFileSummary>,
    total: OrchestrationV2CheckpointFileTotals,
}

impl ChangedFiles {
    pub(crate) fn from_summary(summary: &serde_json::Value) -> Option<Self> {
        let run = RunId(summary["runId"].as_str()?.into());
        let files: Vec<OrchestrationV2CheckpointFileSummary> =
            serde_json::from_value(summary["files"].clone()).ok()?;
        if files.is_empty() {
            return None;
        }
        let total = serde_json::from_value(summary["filesTotal"].clone()).unwrap_or_else(|_| {
            OrchestrationV2CheckpointFileTotals {
                count: files.len() as u64,
                additions: files
                    .iter()
                    .fold(0_u64, |sum, file| sum.saturating_add(file.additions)),
                deletions: files
                    .iter()
                    .fold(0_u64, |sum, file| sum.saturating_add(file.deletions)),
            }
        });
        Some(Self { run, files, total })
    }
}

pub(crate) fn changed_files_card(
    changes: ChangedFiles,
    links: TimelineDiffLinks,
) -> impl IntoElement {
    let paths = changes
        .files
        .iter()
        .map(|file| DiffFileTreeEntry {
            path: file.path.0.clone(),
            status: GitStatus::Modified,
        })
        .collect::<Vec<_>>();
    let tree = Rc::new(diff_file_tree(&paths));
    let has_folders = tree.iter().any(DiffTreeNode::is_directory);
    let stats = Rc::new(
        changes
            .files
            .iter()
            .map(|file| {
                (
                    file.path.0.clone(),
                    DiffLineStat {
                        additions: file.additions,
                        deletions: file.deletions,
                    },
                )
            })
            .collect::<BTreeMap<_, _>>(),
    );
    let first = changes.files[0].path.0.clone();
    let open = links.open;
    let run_id = changes.run.clone();
    let open_file = Rc::new(move |path: &str| open(run_id.clone(), path));
    let full_diff = {
        let open_file = open_file.clone();
        move || open_file(&first)
    };

    let run_id = stored(changes.run);
    let all_expanded = computed(move || links.expanded.with(|ids| ids.contains(&run_id.get())));
    let overrides = signal(BTreeMap::<String, bool>::new());
    let toggle_all = move || {
        overrides.set(BTreeMap::new());
        links.expanded.update(|ids| {
            let id = run_id.get();
            if !ids.remove(&id) {
                ids.insert(id);
            }
        });
    };
    let total = changes.total;
    let hidden = total.count.saturating_sub(changes.files.len() as u64);
    let count = tr(
        if total.count == 1 {
            "{count} changed file"
        } else {
            "{count} changed files"
        },
        &[("count", Value::Int(total.count as i64))],
    );
    let stat = DiffLineStat {
        additions: total.additions,
        deletions: total.deletions,
    };
    view()
        .app_class(tw("mt-4 min-w-0 rounded-lg bg-secondary dark:bg-input/20"))
        .child(
            view()
                .app_class(tw(
                    "flex flex-row items-center justify-between gap-2 px-3 py-2 text-xs",
                ))
                .child(
                    view()
                        .app_class(tw("flex flex-row min-w-0 items-center gap-3 font-medium"))
                        .child(text(count))
                        .child(
                            (stat.additions != 0 || stat.deletions != 0)
                                .then(|| diff_stat_label(stat, "text-xs")),
                        ),
                )
                .child(
                    view()
                        .app_class(tw("flex flex-row shrink-0 items-center gap-1"))
                        .child(has_folders.then(|| {
                            dynamic(move || {
                                let open = all_expanded.get();
                                untracked(|| {
                                    button(
                                        ButtonContent::Icon {
                                            icon: if open {
                                                Icon::ChevronsDownUp
                                            } else {
                                                Icon::ChevronsUpDown
                                            },
                                            label: t(if open {
                                                "Collapse all folders"
                                            } else {
                                                "Expand all folders"
                                            }),
                                        },
                                        ButtonVariant::GhostMuted,
                                        ButtonSize::IconXs,
                                        || false,
                                        toggle_all,
                                    )
                                })
                            })
                        }))
                        .child(
                            view()
                                .tooltip(tooltip(
                                    tooltip_create_handle(),
                                    TooltipOptions::default(),
                                    text(t("Open the full diff")),
                                ))
                                .child(button(
                                    ButtonContent::IconLabel {
                                        label: t("Open diff"),
                                        icon: Icon::FileDiff,
                                    },
                                    ButtonVariant::GhostMuted,
                                    ButtonSize::Xs,
                                    || false,
                                    full_diff.clone(),
                                )),
                        ),
                ),
        )
        .child(dynamic(move || {
            let all = all_expanded.get();
            let expanded = overrides.get();
            untracked(|| {
                let mut rows = Vec::new();
                let mut stack: Vec<_> = tree.iter().rev().map(|node| (node, 0)).collect();
                while let Some((node, depth)) = stack.pop() {
                    let open = expanded.get(&node.id).copied().unwrap_or(all);
                    if open {
                        stack.extend(node.children.iter().rev().map(|child| (child, depth + 1)));
                    }
                    let path = node.id.clone();
                    let on_press = {
                        let open_file = open_file.clone();
                        let is_directory = node.is_directory();
                        move || {
                            if is_directory {
                                overrides.update(|dirs| {
                                    dirs.insert(path.clone(), !open);
                                });
                            } else {
                                open_file(&path);
                            }
                        }
                    };
                    rows.push(
                        changed_files_row(
                            node,
                            stats.get(&node.id).copied(),
                            depth,
                            has_folders,
                            open,
                            on_press,
                        )
                        .into_element(),
                    );
                }
                rows
            })
        }))
        .child((hidden > 0).then(|| {
            let label = tr(
                if hidden == 1 {
                    "{count} more file in the full diff"
                } else {
                    "{count} more files in the full diff"
                },
                &[("count", Value::Int(hidden as i64))],
            );
            view().app_class(tw("px-3 pb-2")).child(button(
                ButtonContent::Label(label),
                ButtonVariant::GhostMuted,
                ButtonSize::Xs,
                || false,
                full_diff,
            ))
        }))
}

fn changed_files_row(
    node: &DiffTreeNode,
    stat: Option<DiffLineStat>,
    depth: usize,
    has_folders: bool,
    open: bool,
    on_press: impl Fn() + 'static,
) -> impl IntoElement {
    nsh_base::button()
        .accessibility_label(SharedString::from(node.label.clone()))
        .on_press(on_press)
        .app_class(tw("flex flex-row h-7 w-full items-center gap-2 rounded-md pr-2 text-left hover:bg-accent/60 focus-visible:ring-2 focus-visible:ring-ring"))
        .pl(px(8.0 + depth as f32 * 14.0))
        .child(node.is_directory().then(|| icon_with_class(
            Icon::ChevronRight, if open {"size-3.5 shrink-0 rotate-90"} else {"size-3.5 shrink-0"},
        )))
        .child((!node.is_directory() && (has_folders || depth > 0))
            .then(|| view().accessible(false).app_class(tw("size-3.5 shrink-0"))))
        .child(icon_with_class(
            if !node.is_directory() { Icon::File } else if open { Icon::Folder } else { Icon::FolderClosed },
            "size-3.5 shrink-0 text-muted-foreground",
        ))
        .child(text(node.label.clone()).app_class(tw("min-w-0 flex-1 truncate font-mono text-xs")))
        .child(stat.map(|stat| diff_stat_label(stat, "shrink-0 text-3xs")))
}

pub(super) fn turn_navigation(
    runtime: DiffPanelRuntime,
    key: ThreadKey,
    snapshot: Signal<Option<Shared<DiffPanelSnapshot>>>,
) -> impl IntoElement {
    let tasks = TaskOwner::here();
    let targets = computed(move || {
        snapshot.with(|s| {
            let s = s.as_ref()?;
            let turn = s.resolved.selected_turn.as_ref()?;
            let index = s.turns.iter().position(|t| t.run_id == turn.run_id)?;
            let scope = |index: usize| s.turns.get(index).map(|turn| turn.run_id.clone());
            Some((scope(index + 1), index.checked_sub(1).and_then(scope)))
        })
    });
    when(
        move || targets.with(Option::is_some),
        move || {
            let step = |label: &str, icon, older| {
                let service = runtime.0.clone();
                let key = key.clone();
                let target = computed(move || {
                    targets.with(|targets| {
                        let (previous, next) = targets.as_ref()?;
                        if older {
                            previous.clone()
                        } else {
                            next.clone()
                        }
                    })
                });
                let label = t(label);
                view()
                    .tooltip(tooltip(
                        tooltip_create_handle(),
                        TooltipOptions::default(),
                        text(label.clone()),
                    ))
                    .child(button(
                        ButtonContent::Icon { icon, label },
                        ButtonVariant::GhostMuted,
                        ButtonSize::IconXs,
                        move || target.with(Option::is_none),
                        move || {
                            if let Some(run_id) = target.get_untracked() {
                                run(
                                    tasks,
                                    service.select_scope(&key, &format!("turn:{}", run_id.0)),
                                );
                            }
                        },
                    ))
            };
            view()
                .app_class(tw("flex flex-row shrink-0 items-center"))
                .child(step("Previous turn", Icon::ChevronLeft, true))
                .child(step("Next turn", Icon::ChevronRight, false))
        },
    )
}
