use std::{fmt::Write as _, rc::Rc};

use nsh_core::prelude::*;
use t3_client::{
    types::{EnvironmentId, ThreadKey},
    work_log::turn_item_detail_revision,
    workspace::{
        diff_panel::tool_call::tool_call_preview,
        project_ops::paths::format_workspace_relative_path,
    },
};
use t3_contracts::{
    orchestration_v2::{
        OrchestrationV2GetTurnItemInput, OrchestrationV2TurnItem, TurnItemFileChange,
    },
    orchestration_v2_id_table::IdOrIndex,
};

use super::WorkEntryRow;
use crate::{
    i18n::t,
    runtime::{Rt, Shared, tasks::watch},
    screens::panel::diff::{diff_stat_label, inline_tool_diff},
    theme::tw,
};

pub(super) fn file_change_inspector(
    row: Memo<Option<WorkEntryRow>>,
    environment: Option<EnvironmentId>,
) -> impl IntoElement {
    let runtime = use_context::<Rt>();
    let projected = computed(move || {
        row.with(|row| {
            let projected = row.as_ref()?.entry.projected_item.as_ref()?;
            matches!(projected.item, OrchestrationV2TurnItem::FileChange(_))
                .then(|| Shared(projected.clone()))
        })
    });
    let target = computed(move || {
        let projected = projected.get()?;
        let OrchestrationV2TurnItem::FileChange(item) = &projected.item else {
            return None;
        };
        if item.diff_str.as_ref().is_some_and(Option::is_some)
            || item.new_str.as_ref().is_some_and(Option::is_some)
            || item.old_str.as_ref().is_some_and(Option::is_some)
        {
            return None;
        }
        let (Some(environment), IdOrIndex::Id(thread), IdOrIndex::Id(id)) = (
            environment.as_ref(),
            &projected.source_thread_id,
            &projected.source_item_id,
        ) else {
            return None;
        };
        Some((
            ThreadKey {
                environment: environment.clone(),
                thread: thread.clone(),
            },
            OrchestrationV2GetTurnItemInput {
                thread_id: thread.clone(),
                item_id: id.clone(),
                revision: Some(Some(turn_item_detail_revision(&projected.item))),
            },
        ))
    });
    dynamic(move || {
        let target = target.get();
        Some(untracked(|| {
            let detail =
                target.and_then(|(key, input)| runtime?.backend().file_change_detail(key, input));
            let pending = signal(detail.is_some());
            let fetched = signal(None);
            let error = signal(None);
            if let Some(detail) = detail {
                watch(async move {
                    match detail.await {
                        Ok(item) => fetched.set(item.map(|item| Shared(Rc::new(item)))),
                        Err(reason) => error.set(Some(reason.to_string())),
                    }
                    pending.set(false);
                });
            }
            dynamic(move || {
                let projected = projected.get()?;
                let repo = row.with(|row| row.as_ref()?.workspace_root.clone());
                let OrchestrationV2TurnItem::FileChange(item) = &projected.item else {
                    return None;
                };
                let fetched = fetched.get();
                let selected = fetched.as_ref().map_or(item.as_ref(), |f| f.0.as_ref());
                Some(untracked(|| {
                    render_file_change(selected, repo.as_deref(), pending, error)
                }))
            })
        }))
    })
}

fn render_file_change(
    item: &TurnItemFileChange,
    workspace_root: Option<&str>,
    pending: Signal<bool>,
    error: Signal<Option<String>>,
) -> AnyElement {
    let path = format_workspace_relative_path(&item.file_name.0, workspace_root);
    let additions = item.additions.flatten();
    let deletions = item.deletions.flatten();
    let preview = tool_call_preview(item);
    let changes = (preview.patch.is_none() && preview.before.is_none() && preview.after.is_none())
        .then(|| {
            let changes = item.changes.as_ref()?.as_ref()?;
            let mut lines = String::new();
            for change in changes {
                if !lines.is_empty() {
                    lines.push('\n');
                }
                let _ = write!(&mut lines, "{} ", change.operation.0);
                if let Some(old) = change.old_path.as_ref().and_then(Option::as_ref) {
                    let _ = write!(&mut lines, "{} → ", old.0);
                }
                lines.push_str(&format_workspace_relative_path(
                    &change.path.0,
                    workspace_root,
                ));
                let kinds = [&change.file_type, &change.mime_type]
                    .into_iter()
                    .filter_map(|kind| Some(kind.as_ref()?.as_ref()?.0.as_str()))
                    .collect::<Vec<_>>();
                if !kinds.is_empty() {
                    let _ = write!(&mut lines, " ({})", kinds.join(", "));
                }
            }
            (!lines.is_empty()).then_some(lines)
        })
        .flatten();
    view()
        .app_class(tw("min-w-0 gap-2 text-xs"))
        .child(
            view()
                .app_class(tw("flex flex-row flex-wrap items-center gap-2"))
                .child(text(path).app_class(tw("font-mono text-muted-foreground")))
                .child((additions.is_some() || deletions.is_some()).then(|| {
                    diff_stat_label(
                        t3_client::workspace::diff_panel::files::DiffLineStat {
                            additions: additions.unwrap_or(0),
                            deletions: deletions.unwrap_or(0),
                        },
                        "",
                    )
                })),
        )
        .child(when(
            move || pending.get(),
            || text(t("Loading tool call diff...")).app_class(tw("text-muted-foreground")),
        ))
        .child(dynamic(move || {
            error
                .get()
                .map(|message| text(message).app_class(tw("text-error/80")))
        }))
        .child(inline_tool_diff(preview))
        .child(changes.map(|lines| {
            scroll().app_class(tw("max-h-80")).child(
                text(lines)
                    .select_text()
                    .app_class(tw("font-mono text-muted-foreground")),
            )
        }))
        .into_element()
}
