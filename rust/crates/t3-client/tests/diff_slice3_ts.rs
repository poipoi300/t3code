#![allow(clippy::unwrap_used)]

use std::{path::Path, process::Command, rc::Rc};

use serde_json::{Value, json};
use t3_client::{
    view_logic::session::review::{
        SelectedLineRange, build_diff_review_comment, restore_diff_review_comment_range,
    },
    workspace::diff_panel::{
        comments::{ExcerptMap, Side, file_diff_metadata, review_comment},
        files::{RenderablePatch, renderable_patch},
        tool_call::tool_call_preview,
    },
};
use t3_contracts::orchestration_v2::OrchestrationV2TurnItem;

const PATCH: &str = "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -10,3 +10,4 @@\n same\n-old\n+new\n+extra\n tail\n@@ -90 +91 @@\n-before\n+after\n";

fn oracle(script: &str, payload: Value) -> Value {
    let web = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../apps/web");
    let output = Command::new("bun")
        .arg("--no-install")
        .arg("-e")
        .arg(script)
        .env("T3_DIFF_ORACLE", payload.to_string())
        .current_dir(web)
        .output()
        .expect("Bun runs the checked-in TypeScript");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn rust_range_comments_match_the_typescript_formatting_and_normalization() {
    let ranges = json!([
        {"start":12,"side":"additions","end":10,"endSide":"additions"},
        {"start":11,"side":"deletions","end":91,"endSide":"additions"},
        {"start":91,"side":"additions","end":11,"endSide":"deletions"},
        {"start":91,"side":"additions","end":12,"endSide":"additions"},
        {"start":987,"side":"additions","end":988,"endSide":"additions"}
    ]);
    let expected = oracle(
        r#"
        import { getRenderablePatch } from "./src/lib/diffRendering";
        import { buildDiffReviewComment, restoreDiffReviewCommentRange } from "./src/reviewCommentContext";
        const {patch, ranges} = JSON.parse(process.env.T3_DIFF_ORACLE);
        const fileDiff = getRenderablePatch(patch, "parity").files[0];
        console.log(JSON.stringify(ranges.map(range => {
            const comment = buildDiffReviewComment({
                id: "range", sectionId: "branch", sectionTitle: "Changes",
                filePath: "src/a.ts", fileDiff, range, text: "\ufeff  Compare. \r\n",
            });
            if (!comment) return null;
            const { selection, ...legacy } = comment;
            return {comment, restored: restoreDiffReviewCommentRange(fileDiff, legacy)};
        })));
    "#,
        json!({"patch":PATCH,"ranges":ranges}),
    );
    let file = file_diff_metadata(PATCH);
    let actual: Vec<_> = ranges
        .as_array()
        .unwrap()
        .iter()
        .map(|range| {
            let range: SelectedLineRange = serde_json::from_value(range.clone()).unwrap();
            let Some(comment) = build_diff_review_comment(
                "range",
                "branch",
                "Changes",
                "src/a.ts",
                &file,
                &range,
                "\u{feff}  Compare. \r\n",
            ) else {
                return Value::Null;
            };
            let mut legacy = comment.clone();
            legacy.selection = None;
            json!({"comment":comment,"restored":restore_diff_review_comment_range(&file, &legacy)})
        })
        .collect();
    assert_eq!(json!(actual), expected);

    let Some(RenderablePatch::Files(files)) = renderable_patch(&Rc::from(PATCH)) else {
        panic!("partial patch");
    };
    let shown: Vec<_> = files.files.iter().collect();
    let map = ExcerptMap::new(&files.files);
    let comment = review_comment(
        "range",
        "branch",
        "Changes",
        &shown,
        &files.source,
        &map,
        Side::New,
        (2, 0),
        "\u{feff}  Compare. \r\n",
    )
    .unwrap();
    assert_eq!(json!(comment), expected[0]["comment"]);
}

#[test]
fn recorded_patch_shapes_match_the_typescript_tool_call_preview() {
    let inputs = json!([
        {"fileName":"src/a.ts", "diffStr":PATCH},
        {"fileName":"src/a.ts", "diffStr":"@@ -1 +1 @@\n-old\n+new\n"},
        {"fileName":"src/a name.ts", "diffStr":"text\nlast line", "changes":[{"operation":"add","path":"src/a name.ts"}]},
        {"fileName":"src/a.ts", "diffStr":"text\nlast line\n", "changes":[{"operation":"delete","path":"src/a.ts"}]},
        {"fileName":"src/a.ts", "oldStr":"before", "newStr":"after\n… output truncated for transport"},
        {"fileName":"src/a.ts", "diffStr":"String to replace not found"}
    ]);
    let expected = oracle(
        r#"
        import { toolCallDiff } from "./src/lib/toolCallDiff";
        console.log(JSON.stringify(JSON.parse(process.env.T3_DIFF_ORACLE).map(input => {
            const {patch, content, truncated} = toolCallDiff(input);
            return {patch: patch ?? null, content, truncated};
        })));
    "#,
        inputs.clone(),
    );
    let actual: Vec<_> = inputs
        .as_array()
        .unwrap()
        .iter()
        .map(|input| {
            let mut value = json!({
                "id":"edit","threadId":"thread","runId":null,"nodeId":null,"providerThreadId":null,
                "providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"ordinal":1,
                "title":null,"startedAt":null,"completedAt":null,"updatedAt":"2026-12-02T00:00:00Z",
                "type":"file_change","status":"completed"
            });
            value
                .as_object_mut()
                .unwrap()
                .extend(input.as_object().unwrap().clone());
            let OrchestrationV2TurnItem::FileChange(item) = serde_json::from_value(value).unwrap()
            else {
                panic!("file edit");
            };
            let preview = tool_call_preview(&item);
            let patch = preview.patch.map(|patch| match patch {
                RenderablePatch::Files(files) => files.source.clone(),
                RenderablePatch::Raw(text) => text,
            });
            let content: Vec<_> = [
                ("Recorded content before", preview.before),
                ("Recorded content after", preview.after),
            ]
            .into_iter()
            .filter_map(|(label, text)| Some(json!({"label":label,"text":text?})))
            .collect();
            json!({"patch":patch,"content":content,"truncated":preview.truncated})
        })
        .collect();
    assert_eq!(json!(actual), expected);
}

#[test]
fn a_truncated_tool_patch_without_complete_hunks_keeps_its_recorded_text() {
    let header = "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n";
    let unfinished = "@@ -1,3 +1,3 @@\n context\n-old\n+replacement";
    for prefix in ["", header] {
        let recorded_text = format!("{prefix}{unfinished}");
        let item = json!({
            "id":"edit","threadId":"thread","runId":null,"nodeId":null,"providerThreadId":null,
            "providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"ordinal":1,
            "title":null,"startedAt":null,"completedAt":null,"updatedAt":"2026-12-02T00:00:00Z",
            "type":"file_change","status":"completed","fileName":"src/a.ts",
            "diffStr":format!("{recorded_text}\n… output truncated for transport")
        });
        let OrchestrationV2TurnItem::FileChange(item) = serde_json::from_value(item).unwrap()
        else {
            panic!("file edit");
        };
        let preview = tool_call_preview(&item);
        assert!(preview.truncated);
        assert_eq!(
            preview.patch,
            Some(RenderablePatch::Raw(Rc::from(recorded_text)))
        );
    }
}

#[test]
fn recorded_tool_content_is_capped_at_a_utf8_boundary() {
    let source = format!("x{}", "é".repeat(256 * 1024));
    let item = json!({
        "id":"edit","threadId":"thread","runId":null,"nodeId":null,"providerThreadId":null,
        "providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"ordinal":1,
        "title":null,"startedAt":null,"completedAt":null,"updatedAt":"2026-12-02T00:00:00Z",
        "type":"file_change","status":"completed","fileName":"src/a.ts","newStr":source
    });
    let OrchestrationV2TurnItem::FileChange(item) = serde_json::from_value(item).unwrap() else {
        panic!("file edit");
    };
    let preview = tool_call_preview(&item);
    assert!(preview.truncated);
    assert_eq!(preview.after.as_deref(), Some(&source[..256 * 1024 - 1]));
}

#[test]
fn tool_call_whitespace_hunks_match_the_typescript_filter() {
    let patches = [
        "diff --git a/a.ts b/a.ts\n@@ -4,3 +8,4 @@\n-old\n-const gap=1;\n+new\n+const\u{feff}gap =1;\n+extra\n tail\n",
        "diff --git a/a.ts b/a.ts\n@@ -10 +12 @@\n-left = 1\n+left=1\n@@ -50 +61 @@\n-right\n+different\n",
        "diff --git a/a.ts b/a.ts\n@@ -5,0 +5,2 @@\n+one\n+two\n",
        "diff --git a/a.ts b/a.ts\n@@ -1 +1 @@\n-a \t= 4\n+a=4",
    ];
    let expected = oracle(
        r#"
        import { getRenderablePatch } from "./src/lib/diffRendering";
        const patches = JSON.parse(process.env.T3_DIFF_ORACLE);
        console.log(JSON.stringify(patches.map((patch) => {
            const file = getRenderablePatch(patch, "whitespace", { ignoreWhitespace: true }).files[0];
            return {
                additions: file.hunks.reduce((sum, hunk) => sum + hunk.additionLines, 0),
                deletions: file.hunks.reduce((sum, hunk) => sum + hunk.deletionLines, 0),
                lines: file.hunks.map((hunk) => [
                    hunk.deletionStart, hunk.deletionCount, hunk.additionStart, hunk.additionCount
                ]),
            };
        })));
        "#,
        json!(patches),
    );
    let actual = patches.map(|patch| {
        let Some(RenderablePatch::Files(files)) = renderable_patch(&Rc::from(patch)) else {
            panic!("a recorded file patch");
        };
        let filtered = files.without_tool_whitespace();
        assert_eq!(filtered.source.ends_with('\n'), patch.ends_with('\n'));
        let file = &filtered.files[0];
        let lines = file
            .hunk_lines
            .iter()
            .map(|hunk| {
                [
                    hunk.old_start,
                    hunk.old_lines,
                    hunk.new_start,
                    hunk.new_lines,
                ]
            })
            .collect::<Vec<_>>();
        json!({"additions":file.additions, "deletions":file.deletions, "lines":lines})
    });
    assert_eq!(json!(actual), expected);
}

/// A recorded hunk at the preview cap whose sides share nothing: the exact search must stay within
/// its budget (without it this shape needs gigabytes) and the file must still come back.
#[test]
fn tool_call_whitespace_filter_is_bounded_on_a_hostile_hunk() {
    let lines = 40_000;
    let mut patch = format!("diff --git a/a.ts b/a.ts\n@@ -1,{lines} +1,{lines} @@\n");
    patch.push_str(&"-a\n".repeat(lines));
    patch.push_str(&"+b\n".repeat(lines));
    let Some(RenderablePatch::Files(files)) = renderable_patch(&Rc::from(patch.as_str())) else {
        panic!("a recorded file patch");
    };
    assert_eq!(files.without_tool_whitespace().files.len(), 1);
}

#[test]
fn tool_call_whitespace_keeps_the_webs_repeated_line_alignment() {
    use t3_client::view_logic::session::review::HunkContent;

    let patches = [
        "diff --git a/a.ts b/a.ts\n@@ -1 +1,3 @@\n-a \n+b\n+a\n+a\n",
        "diff --git a/a.ts b/a.ts\n@@ -1,3 +1 @@\n-b\n-a\n-a\n+a \n",
        "diff --git a/a.ts b/a.ts\n@@ -1,3 +1,3 @@\n-a\n-b \n-a\n+b\n+a \n+b\n",
    ];
    let sequences = (1..=3)
        .flat_map(|len| (0..1 << len).map(move |bits| (len, bits)))
        .collect::<Vec<_>>();
    let mut patches = patches.map(str::to_owned).to_vec();
    for &(old_len, old_bits) in &sequences {
        for &(new_len, new_bits) in &sequences {
            let mut patch = format!("diff --git a/a.ts b/a.ts\n@@ -1,{old_len} +1,{new_len} @@\n");
            for n in 0..old_len {
                patch.push_str(if old_bits & (1 << n) == 0 {
                    "-a \n"
                } else {
                    "-b \n"
                });
            }
            for n in 0..new_len {
                patch.push_str(if new_bits & (1 << n) == 0 {
                    "+a\n"
                } else {
                    "+b\n"
                });
            }
            patches.push(patch);
        }
    }
    let expected = oracle(
        r#"
        import { getRenderablePatch } from "./src/lib/diffRendering";
        const patches = JSON.parse(process.env.T3_DIFF_ORACLE);
        console.log(JSON.stringify(patches.map((patch) => {
            const file = getRenderablePatch(patch, "repeated", { ignoreWhitespace: true }).files[0];
            return file.hunks[0].hunkContent.map((run) =>
                run.type === "context" ? [run.lines] : [run.deletions, run.additions]
            );
        })));
        "#,
        json!(patches),
    );
    let expected = expected.as_array().unwrap();
    assert_eq!(patches.len(), expected.len());
    for (patch, expected) in patches.iter().zip(expected) {
        let Some(RenderablePatch::Files(files)) = renderable_patch(&Rc::from(patch.as_str()))
        else {
            panic!("a recorded file patch");
        };
        let filtered = files.without_tool_whitespace();
        let runs = &file_diff_metadata(&filtered.source).hunks[0].hunk_content;
        let actual = runs
            .iter()
            .map(|run| match run {
                HunkContent::Context { lines } => json!([lines]),
                HunkContent::Change {
                    deletions,
                    additions,
                } => json!([deletions, additions]),
            })
            .collect::<Vec<_>>();
        assert_eq!(&json!(actual), expected, "{patch}");
    }
}

/// Hunks the exact jsdiff-order search gives up on fall back to imara's linear-space Myers. The
/// budget is shared across the preview, so a costly first hunk sends every later hunk there too.
/// Both searches find a shortest edit script, so the counts must still be TypeScript's.
#[test]
fn tool_call_whitespace_fallback_hunks_match_the_typescript_counts() {
    // A small linear congruential generator: the same lines on every run.
    let mut seed = 0x2545_f491_u32;
    let mut coin = move || {
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        (seed >> 16) & 1 == 1
    };
    let hunk = |start: usize, old: &[String], new: &[String]| {
        let mut hunk = format!("@@ -{start},{} +{start},{} @@\n", old.len(), new.len());
        for line in old {
            hunk.push_str(&format!("-{line}\n"));
        }
        for line in new {
            hunk.push_str(&format!("+{line}\n"));
        }
        hunk
    };
    let unrelated = |n: usize| (vec!["a".to_owned(); n], vec!["b".to_owned(); n]);
    let file = "diff --git a/a.ts b/a.ts\n";

    // 1. A costly hunk spends the budget; the hunks after it are cheap but use the fallback.
    let (old, new) = unrelated(2_000);
    let mut spent_first = format!("{file}{}", hunk(1, &old, &new));
    spent_first.push_str("@@ -3000,3 +3000,3 @@\n-a\n-b \n-a\n+b\n+a \n+b\n");
    let old: Vec<String> = (0..600)
        .map(|i| {
            if i % 3 == 0 {
                format!("keep{i} ")
            } else {
                format!("old{i}")
            }
        })
        .collect();
    let new: Vec<String> = (0..600)
        .map(|i| {
            if i % 3 == 0 {
                format!("\tkeep{i}")
            } else {
                format!("new{i}")
            }
        })
        .collect();
    spent_first.push_str(&hunk(4_000, &old, &new));

    // 2. Two random two-letter sides: many shortest scripts, so the search must pick one of them.
    let random = |n: usize, space: &str, coin: &mut dyn FnMut() -> bool| {
        (0..n)
            .map(|_| format!("{}{space}", if coin() { "x" } else { "y" }))
            .collect::<Vec<_>>()
    };
    let old = random(1_500, " \t", &mut coin);
    let new = random(1_500, "", &mut coin);
    let random_sides = format!("{file}{}", hunk(1, &old, &new));

    // 3. A repeating block shifted by a few lines, with whitespace-only edits on every line.
    let old: Vec<String> = (0..2_400).map(|i| format!("row{}", i % 40)).collect();
    let new: Vec<String> = (7..2_407)
        .map(|i| format!(" row{} ", (i * 7) % 40))
        .collect();
    let shifted = format!("{file}{}", hunk(10, &old, &new));

    // 4. The fallback keeps a final line that has no newline.
    let (old, new) = unrelated(1_000);
    let mut no_newline = format!("{file}{}", hunk(1, &old, &new));
    no_newline.push_str(
        "@@ -2000,2 +2000,2 @@\n-tail \n-end\n+tail\n+end\n\\ No newline at end of file\n",
    );

    let patches = [spent_first, random_sides, shifted, no_newline];
    let expected = oracle(
        r#"
        import { getRenderablePatch } from "./src/lib/diffRendering";
        const patches = JSON.parse(process.env.T3_DIFF_ORACLE);
        console.log(JSON.stringify(patches.map((patch) => {
            const file = getRenderablePatch(patch, "fallback", { ignoreWhitespace: true }).files[0];
            return {
                additions: file.hunks.reduce((sum, hunk) => sum + hunk.additionLines, 0),
                deletions: file.hunks.reduce((sum, hunk) => sum + hunk.deletionLines, 0),
                lines: file.hunks.map((hunk) => [
                    hunk.deletionStart, hunk.deletionCount, hunk.additionStart, hunk.additionCount
                ]),
            };
        })));
        "#,
        json!(patches),
    );
    let actual = patches.map(|patch| {
        let Some(RenderablePatch::Files(files)) = renderable_patch(&Rc::from(patch.as_str()))
        else {
            panic!("a recorded file patch");
        };
        let filtered = files.without_tool_whitespace();
        assert_eq!(filtered.files.len(), 1);
        let file = &filtered.files[0];
        let lines = file
            .hunk_lines
            .iter()
            .map(|hunk| {
                [
                    hunk.old_start,
                    hunk.old_lines,
                    hunk.new_start,
                    hunk.new_lines,
                ]
            })
            .collect::<Vec<_>>();
        json!({"additions":file.additions, "deletions":file.deletions, "lines":lines})
    });
    assert_eq!(json!(actual), expected);
}
