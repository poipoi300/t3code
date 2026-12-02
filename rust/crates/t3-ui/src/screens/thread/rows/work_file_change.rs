use std::fmt::Write as _;

use nsh_core::prelude::*;
use t3_client::{
    types::ThreadKey,
    work_log::turn_item_detail_revision,
    workspace::{
        diff_panel::tool_call::failed_file_change_text,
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
    i18n::{formats, t},
    screens::panel::diff::tool_diff_opener,
    theme::tw,
    ui::button::{ButtonContent, ButtonSize, ButtonVariant, button},
};

pub(super) fn file_change_inspector(
    row: Memo<Option<WorkEntryRow>>,
    thread: Option<ThreadKey>,
) -> impl IntoElement {
    let open = thread.and_then(tool_diff_opener).map(std::rc::Rc::new);
    dynamic(move || {
        let row = row.get()?;
        let projected = row.entry.projected_item.as_ref()?;
        let OrchestrationV2TurnItem::FileChange(item) = &projected.item else {
            return None;
        };
        let control = match (
            &open,
            &projected.source_thread_id,
            &projected.source_item_id,
        ) {
            (Some(open), IdOrIndex::Id(thread), IdOrIndex::Id(id)) => {
                let open = open.clone();
                let input = OrchestrationV2GetTurnItemInput {
                    thread_id: thread.clone(),
                    item_id: id.clone(),
                    revision: Some(Some(turn_item_detail_revision(&projected.item))),
                };
                Some(
                    button(
                        ButtonContent::Label(t("Open diff")),
                        ButtonVariant::Outline,
                        ButtonSize::Xs,
                        || false,
                        move || open(input.clone()),
                    )
                    .into_element(),
                )
            }
            _ => None,
        };
        Some(render_file_change(
            item,
            row.workspace_root.as_deref(),
            control,
        ))
    })
}

fn render_file_change(
    item: &TurnItemFileChange,
    workspace_root: Option<&str>,
    open: Option<AnyElement>,
) -> AnyElement {
    let path = format_workspace_relative_path(&item.file_name.0, workspace_root);
    let additions = item.additions.flatten();
    let deletions = item.deletions.flatten();
    let changes = item.changes.as_ref().and_then(|changes| {
        let changes = changes.as_ref()?;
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
    });
    view()
        .app_class(tw("min-w-0 gap-2 text-xs"))
        .child(
            view()
                .app_class(tw("flex flex-row flex-wrap items-center gap-2"))
                .child(text(path).app_class(tw("font-mono text-muted-foreground")))
                .child((additions.is_some() || deletions.is_some()).then(|| {
                    let format = formats();
                    let additions =
                        format.number(additions.unwrap_or(0) as f64, Default::default());
                    let deletions =
                        format.number(deletions.unwrap_or(0) as f64, Default::default());
                    view()
                        .app_class(tw("flex flex-row items-center gap-1"))
                        .child(text(format!("+{additions}")).app_class(tw("text-diff-addition")))
                        .child(text(format!("-{deletions}")).app_class(tw("text-diff-deletion")))
                }))
                .child(open),
        )
        .child(failed_file_change_text(item).map(|value| {
            scroll().app_class(tw("max-h-80")).child(
                text(value.to_owned())
                    .select_text()
                    .app_class(tw("font-mono text-muted-foreground")),
            )
        }))
        .child(changes.map(|lines| {
            scroll().app_class(tw("max-h-80")).child(
                text(lines)
                    .select_text()
                    .app_class(tw("font-mono text-muted-foreground")),
            )
        }))
        .into_element()
}
