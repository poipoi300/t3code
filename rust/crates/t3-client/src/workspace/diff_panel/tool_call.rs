//! The recorded file-change preview from apps/web/src/lib/toolCallDiff.ts.

use std::rc::Rc;

use t3_contracts::orchestration_v2::{OrchestrationV2TurnItemStatus, TurnItemFileChange};

use super::files::{RenderablePatch, complete_patch_prefix, renderable_patch};
use crate::view_logic::JsTrim;

const TRANSPORT_LIMIT: usize = 256 * 1024;
const TRANSPORT_MARKER: &str = "\n… output truncated for transport";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallPreview {
    pub patch: Option<RenderablePatch>,
    pub before: Option<String>,
    pub after: Option<String>,
    pub truncated: bool,
    pub recorded_file_count: usize,
}

fn recorded(value: Option<&str>) -> (Option<&str>, bool) {
    let Some(value) = value else {
        return (None, false);
    };
    let end = value.floor_char_boundary(TRANSPORT_LIMIT.min(value.len()));
    match value.strip_suffix(TRANSPORT_MARKER) {
        Some(text) => (Some(&text[..end.min(text.len())]), true),
        None => (Some(&value[..end]), end < value.len()),
    }
}

pub fn failed_file_change_text(item: &TurnItemFileChange) -> Option<&str> {
    if item.status != OrchestrationV2TurnItemStatus::Failed {
        return None;
    }
    recorded(item.diff_str.as_ref().and_then(|s| s.as_deref()))
        .0
        .filter(|text| !text.js_trim().is_empty())
}

pub fn tool_call_preview(item: &TurnItemFileChange) -> ToolCallPreview {
    let (diff, cut_diff) = recorded(item.diff_str.as_ref().and_then(|s| s.as_deref()));
    let changes = item.changes.as_ref().and_then(Option::as_ref);
    let change = changes.and_then(|changes| changes.first());
    let operation = change.map(|change| change.operation.0.as_str());
    let raw = matches!(operation, Some("add" | "delete"));
    let empty = diff.filter(|text| text.is_empty());
    let (before, cut_before) = recorded(
        item.old_str
            .as_ref()
            .and_then(|s| s.as_deref())
            .or_else(|| (operation == Some("delete")).then_some(empty).flatten()),
    );
    let (after, cut_after) = recorded(
        item.new_str
            .as_ref()
            .and_then(|s| s.as_deref())
            .or_else(|| (operation == Some("add")).then_some(empty).flatten()),
    );
    let patch = diff
        .filter(|text| !text.js_trim().is_empty())
        .and_then(|text| {
            let has_headers = text.starts_with("diff --git ") || text.starts_with("--- ");
            let complete = if cut_diff && has_headers {
                complete_patch_prefix(text)
            } else {
                text
            };
            let parsed = renderable_patch(&Rc::from(complete));
            if has_headers && !raw {
                return parsed;
            }
            if has_headers
                && let Some(RenderablePatch::Files(files)) = &parsed
                && files.files.iter().all(|file| {
                    let path = file.path().replace('\\', "/");
                    file.hunks > 0
                        && changes.into_iter().flatten().any(|change| {
                            let recorded_path = change.path.0.replace('\\', "/");
                            (recorded_path == path
                                || recorded_path
                                    .strip_suffix(&path)
                                    .is_some_and(|parent| parent.ends_with('/')))
                                && match change.operation.0.as_str() {
                                    "add" => file.deletions == 0,
                                    "delete" => file.additions == 0,
                                    _ => true,
                                }
                        })
                })
            {
                return parsed;
            }
            if !raw && !text.js_trim_start().starts_with("@@ ") {
                return parsed;
            }
            let old = change
                .and_then(|change| change.old_path.as_ref()?.as_ref())
                .map_or(item.file_name.0.as_str(), |path| path.0.as_str());
            let new = change.map_or(item.file_name.0.as_str(), |change| change.path.0.as_str());
            let quote =
                |prefix, path| serde_json::Value::String(format!("{prefix}/{path}")).to_string();
            let a = quote("a", old);
            let b = quote("b", new);
            let added = operation == Some("add");
            let deleted = operation == Some("delete");
            let before = if added { "/dev/null" } else { &a };
            let after = if deleted { "/dev/null" } else { &b };
            let mut full = format!("diff --git {a} {b}\n--- {before}\n+++ {after}\n");
            if raw {
                use std::fmt::Write as _;
                let final_newline = text.ends_with('\n');
                let lines = text.strip_suffix('\n').unwrap_or(text);
                let count = lines.split('\n').count();
                let range = format!("1,{count}");
                let (old, new, marker) = if added {
                    ("0,0", range.as_str(), '+')
                } else {
                    (range.as_str(), "0,0", '-')
                };
                let _ = writeln!(full, "@@ -{old} +{new} @@");
                for line in lines.split('\n') {
                    let _ = writeln!(full, "{marker}{line}");
                }
                if !final_newline {
                    full.push_str("\\ No newline at end of file\n");
                }
            } else {
                full.push_str(text.js_trim_start());
                if cut_diff {
                    full.truncate(complete_patch_prefix(&full).len());
                }
            }
            renderable_patch(&Rc::from(full))
        });
    let recorded_diff = diff.filter(|text| !text.js_trim().is_empty());
    let has_diff = recorded_diff.is_some();
    let patch = patch.or_else(|| {
        recorded_diff
            .filter(|_| cut_diff)
            .map(|text| RenderablePatch::Raw(Rc::from(text)))
    });
    ToolCallPreview {
        patch,
        before: before.filter(|_| !has_diff).map(str::to_owned),
        after: after.filter(|_| !has_diff).map(str::to_owned),
        truncated: cut_diff || cut_before || cut_after,
        recorded_file_count: changes.map_or(0, Vec::len),
    }
}
