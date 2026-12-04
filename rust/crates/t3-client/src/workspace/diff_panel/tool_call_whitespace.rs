//! Filter recorded tool-call hunks as `hideWhitespaceChanges` in diffRendering.ts does.

use std::rc::Rc;

use imara_diff::{Algorithm, Diff, InternedInput};

use super::{PatchFiles, parse_hunk_header, parse_patch_files, split_at_line_prefix};
use crate::view_logic::is_js_whitespace;

#[path = "tool_call_alignment.rs"]
mod alignment;

// Bound jsdiff-compatible work across the whole preview. Use the linear-space Myers
// implementation for hunks that exhaust it.
const EXACT_ALIGNMENT_WORK: usize = 256 * 1024;
// The fallback's minimal variant finds a shortest edit script, as jsdiff does, so its counts are
// TypeScript's; it takes up to (N+M)·D steps. Each hunk is charged its (N+M)² ceiling against this
// preview-wide budget. Past it, imara's heuristic Myers bounds the time but can report a few
// percent more changed lines than TypeScript (1,972 against 1,801 on a shifted 2,400-line block).
const MINIMAL_FALLBACK_WORK: usize = 64 * 1024 * 1024;

struct Budget {
    exact: usize,
    minimal: usize,
}

impl Budget {
    const fn new() -> Self {
        Self {
            exact: EXACT_ALIGNMENT_WORK,
            minimal: MINIMAL_FALLBACK_WORK,
        }
    }

    /// The fallback for a hunk of `lines` lines, charging its ceiling when it can be minimal.
    fn fallback(&mut self, lines: usize) -> Algorithm {
        match self.minimal.checked_sub(lines.saturating_mul(lines)) {
            Some(left) => {
                self.minimal = left;
                Algorithm::MyersMinimal
            }
            None => Algorithm::Myers,
        }
    }
}

pub(super) fn filter(files: &Rc<PatchFiles>) -> Rc<PatchFiles> {
    let mut patch = String::with_capacity(files.source.len());
    let mut copied = 0;
    let mut budget = Budget::new();
    for file in &files.files {
        patch.push_str(&files.source[copied..file.range.start]);
        for block in split_at_line_prefix(&files.source, file.range.clone(), "@@ ") {
            let block = &files.source[block];
            if rewrite_hunk(block, &mut patch, &mut budget).is_none() {
                patch.push_str(block);
            }
        }
        copied = file.range.end;
    }
    patch.push_str(&files.source[copied..]);
    if patch == files.source.as_ref() {
        return files.clone();
    }
    Rc::new(PatchFiles {
        files: parse_patch_files(&patch),
        source: Rc::from(patch),
    })
}

#[derive(Clone, Copy)]
struct Line<'a> {
    text: &'a str,
    no_newline: Option<&'a str>,
}

fn write_lines(patch: &mut String, prefix: char, lines: &[Line<'_>]) {
    for line in lines {
        if !patch.ends_with('\n') {
            patch.push('\n');
        }
        patch.push(prefix);
        patch.push_str(line.text);
        if let Some(marker) = line.no_newline {
            patch.push_str(marker);
        }
    }
}

fn rewrite_hunk(block: &str, patch: &mut String, budget: &mut Budget) -> Option<()> {
    let mut lines = block.split_inclusive('\n').peekable();
    let header_line = lines.next()?;
    let header = parse_hunk_header(header_line)?;
    let (mut old_left, mut new_left) = (header.deletion_count, header.addition_count);
    if old_left == 0 || new_left == 0 {
        return None;
    }
    let (mut before, mut after) = (Vec::new(), Vec::new());
    while (old_left, new_left) != (0, 0) {
        let line = lines.next()?;
        let (is_old, is_new) = match line.as_bytes().first() {
            Some(b' ') => (true, true),
            Some(b'-') => (true, false),
            Some(b'+') => (false, true),
            _ => return None,
        };
        old_left = old_left.checked_sub(u64::from(is_old))?;
        new_left = new_left.checked_sub(u64::from(is_new))?;
        let line = Line {
            text: &line[1..],
            no_newline: lines.next_if(|next| next.starts_with('\\')),
        };
        if is_old {
            before.push(line);
        }
        if is_new {
            after.push(line);
        }
    }

    let normalize = |line: &Line<'_>| {
        line.text
            .chars()
            .filter(|&ch| !is_js_whitespace(ch))
            .collect::<String>()
    };
    let mut input = InternedInput::default();
    input.update_before(before.iter().map(normalize));
    input.update_after(after.iter().map(normalize));
    let changes =
        alignment::align(&input.before, &input.after, &mut budget.exact).unwrap_or_else(|| {
            let algorithm = budget.fallback(before.len() + after.len());
            Diff::compute(algorithm, &input).hunks().collect()
        });

    patch.push_str(header_line);
    let mut next = 0;
    for hunk in changes {
        let old = hunk.before.start as usize..hunk.before.end as usize;
        let new = hunk.after.start as usize..hunk.after.end as usize;
        // A unified context row has one text value. Keep the recorded new-side spelling.
        write_lines(patch, ' ', &after[next..new.start]);
        write_lines(patch, '-', &before[old]);
        next = new.end;
        write_lines(patch, '+', &after[new]);
    }
    write_lines(patch, ' ', &after[next..]);
    patch.extend(lines);
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unrelated_hunk(lines: usize) -> String {
        let mut hunk = format!("@@ -1,{lines} +1,{lines} @@\n");
        hunk.push_str(&"-a\n".repeat(lines));
        hunk.push_str(&"+b\n".repeat(lines));
        hunk
    }

    /// Two unrelated sides cost the exact search about (2n)^2 / 2 steps, far past the budget at
    /// this size; the hunk must fall back to linear-space Myers rather than keep searching.
    #[test]
    fn a_hunk_too_costly_to_align_exactly_spends_the_budget_and_still_rewrites() {
        let lines = 2_000;
        let mut patch = String::new();
        let mut budget = Budget::new();
        assert_eq!(
            rewrite_hunk(&unrelated_hunk(lines), &mut patch, &mut budget),
            Some(())
        );
        assert_eq!(
            budget.exact, 0,
            "the exact search stopped before the budget ran out"
        );
        assert_eq!(patch.matches("-a\n").count(), lines);
        assert_eq!(patch.matches("+b\n").count(), lines);
    }

    /// Two random two-letter sides, with whitespace on the old side only. Heuristic Myers reports
    /// more changes here than a shortest edit script has.
    fn ambiguous_hunk() -> String {
        let mut seed = 0x2545_f491_u32;
        let mut line = move |prefix: char, space: &str| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let letter = if (seed >> 16) & 1 == 1 { "x" } else { "y" };
            format!("{prefix}{letter}{space}\n")
        };
        let lines = 1_500;
        let mut hunk = format!("@@ -1,{lines} +1,{lines} @@\n");
        for _ in 0..lines {
            hunk.push_str(&line('-', " \t"));
        }
        for _ in 0..lines {
            hunk.push_str(&line('+', ""));
        }
        hunk
    }

    fn changed_lines(patch: &str) -> (usize, usize) {
        let lines = patch.lines().skip(1);
        let removed = lines.clone().filter(|line| line.starts_with('-')).count();
        (removed, lines.filter(|line| line.starts_with('+')).count())
    }

    #[test]
    fn a_fallback_hunk_within_the_minimal_budget_is_charged_its_ceiling_and_is_shortest() {
        let (mut minimal, mut heuristic) = (String::new(), String::new());
        let mut budget = Budget {
            exact: 0,
            minimal: MINIMAL_FALLBACK_WORK,
        };
        rewrite_hunk(&ambiguous_hunk(), &mut minimal, &mut budget).unwrap();
        assert_eq!(budget.minimal, MINIMAL_FALLBACK_WORK - 3_000 * 3_000);
        let mut spent = Budget {
            exact: 0,
            minimal: 3_000 * 3_000 - 1,
        };
        rewrite_hunk(&ambiguous_hunk(), &mut heuristic, &mut spent).unwrap();
        assert_eq!(
            spent.minimal,
            3_000 * 3_000 - 1,
            "a hunk past the budget is not charged"
        );
        // TypeScript's jsdiff reports 290 of each (`diff_slice3_ts.rs`).
        assert_eq!(changed_lines(&minimal), (290, 290));
        assert_eq!(changed_lines(&heuristic), (294, 294));
    }
}
