//! Bounded forward Myers search with jsdiff's diagonal order and tie-breaking.

use imara_diff::{Hunk, Token};

#[derive(Clone, Copy)]
struct Path {
    old: usize,
    new: usize,
    common: usize,
    previous: Option<usize>,
}

fn spend(remaining: &mut usize) -> Option<()> {
    *remaining = remaining.checked_sub(1)?;
    Some(())
}

fn match_lines(
    path: &mut Path,
    before: &[Token],
    after: &[Token],
    remaining: &mut usize,
) -> Option<()> {
    while let (Some(old), Some(new)) = (before.get(path.old), after.get(path.new)) {
        spend(remaining)?;
        if old != new {
            break;
        }
        path.old += 1;
        path.new += 1;
        path.common += 1;
    }
    Some(())
}

fn changes(paths: &[Path], before: usize, after: usize) -> Vec<Hunk> {
    let mut matches = vec![(before, after, 0)];
    let mut path = paths.last();
    while let Some(current) = path {
        if current.common != 0 {
            matches.push((
                current.old - current.common,
                current.new - current.common,
                current.common,
            ));
        }
        path = current.previous.map(|index| &paths[index]);
    }

    let (mut old, mut new) = (0, 0);
    let mut hunks = Vec::new();
    for (old_start, new_start, common) in matches.into_iter().rev() {
        if (old, new) != (old_start, new_start) {
            hunks.push(Hunk {
                before: old as u32..old_start as u32,
                after: new as u32..new_start as u32,
            });
        }
        old = old_start + common;
        new = new_start + common;
    }
    hunks
}

pub(super) fn align(before: &[Token], after: &[Token], remaining: &mut usize) -> Option<Vec<Hunk>> {
    spend(remaining)?;
    let (old_len, new_len) = (before.len(), after.len());
    let mut origin = Path {
        old: 0,
        new: 0,
        common: 0,
        previous: None,
    };
    match_lines(&mut origin, before, after, remaining)?;
    if (origin.old, origin.new) == (old_len, new_len) {
        return Some(Vec::new());
    }

    let mut paths = vec![origin];
    // Diagonals index old position minus new position, with one spare slot at each edge.
    let total = old_len + new_len;
    let offset = total as isize + 1;
    let mut edges = vec![None; total * 2 + 3];
    edges[offset as usize] = Some(0);
    let (mut first, mut last) = (-(total as isize), total as isize);
    for edits in 1..=total as isize {
        let mut diagonal = first.max(-edits);
        while diagonal <= last.min(edits) {
            spend(remaining)?;
            let slot = (diagonal + offset) as usize;
            let remove = edges[slot - 1]
                .take()
                .filter(|&index| paths[index].old < old_len);
            let add = edges[slot + 1].filter(|&index| paths[index].new < new_len);
            let (previous, removed) = match (remove, add) {
                (Some(r), Some(a)) if paths[r].old < paths[a].old => (a, false),
                (Some(r), _) => (r, true),
                (None, Some(a)) => (a, false),
                (None, None) => {
                    edges[slot] = None;
                    diagonal += 2;
                    continue;
                }
            };
            let parent = paths[previous];
            let mut path = Path {
                old: parent.old + usize::from(removed),
                new: parent.new + usize::from(!removed),
                common: 0,
                previous: Some(previous),
            };
            match_lines(&mut path, before, after, remaining)?;
            edges[slot] = Some(paths.len());
            paths.push(path);
            if (path.old, path.new) == (old_len, new_len) {
                return Some(changes(&paths, old_len, new_len));
            }
            if path.old == old_len {
                last = last.min(diagonal - 1);
            }
            if path.new == new_len {
                first = first.max(diagonal + 1);
            }
            diagonal += 2;
        }
    }
    None
}
