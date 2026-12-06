use similar::{Algorithm, DiffOp, TextDiff};
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthChar;

/// A text patch selected from multiple algorithms without allowing the UI to stall.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChosenDiff {
    pub algorithm: Algorithm,
    pub patch: String,
}

/// Display tab width. Terminals give `\t` no cell at all, so text is expanded
/// before it reaches the screen; the raw patch keeps its tabs for `git apply`.
pub const TAB_WIDTH: usize = 4;

/// Expand each tab to the next `TAB_WIDTH` stop, counting columns per line.
pub fn expand_tabs(text: &str) -> String {
    let mut expanded = String::with_capacity(text.len());
    let mut column = 0;
    for character in text.chars() {
        match character {
            '\t' => {
                let fill = TAB_WIDTH - column % TAB_WIDTH;
                expanded.extend(std::iter::repeat_n(' ', fill));
                column += fill;
            }
            '\n' => {
                expanded.push('\n');
                column = 0;
            }
            _ => {
                expanded.push(character);
                column += UnicodeWidthChar::width(character).unwrap_or(0);
            }
        }
    }
    expanded
}

/// Select the smallest unified patch found within `budget`.
///
/// Myers is generally a good default; patience often produces a much clearer patch
/// when code has moved. Both obey their configured timeouts. The caller retains its
/// existing Git patch when this returns `None`.
pub fn smallest_unified_diff(
    old: &str,
    new: &str,
    old_name: &str,
    new_name: &str,
    context_lines: usize,
    budget: Duration,
) -> Option<ChosenDiff> {
    const MAX_TEXT_BYTES: usize = 8 * 1024 * 1024;
    if budget.is_zero()
        || old.len().saturating_add(new.len()) > MAX_TEXT_BYTES
        || old.contains('\0')
        || new.contains('\0')
    {
        return None;
    }
    let started = Instant::now();
    let algorithms = [Algorithm::Myers, Algorithm::Patience];
    let mut best: Option<ChosenDiff> = None;
    for (index, algorithm) in algorithms.into_iter().enumerate() {
        let elapsed = started.elapsed();
        if elapsed >= budget {
            break;
        }
        let remaining = budget.saturating_sub(elapsed);
        let slots_left = algorithms.len() - index;
        let timeout = remaining
            .checked_div(slots_left as u32)
            .unwrap_or(remaining);
        let diff = TextDiff::configure()
            .algorithm(algorithm)
            .timeout(timeout)
            .diff_lines(old, new);
        let old_lines: &[&str] = &diff.iter_old_slices().collect::<Vec<_>>();
        let new_lines: &[&str] = &diff.iter_new_slices().collect::<Vec<_>>();
        let mut old_changed = vec![false; old_lines.len()];
        let mut new_changed = vec![false; new_lines.len()];
        for op in diff.ops() {
            match *op {
                DiffOp::Equal { .. } => {}
                DiffOp::Delete {
                    old_index, old_len, ..
                } => {
                    old_changed[old_index..old_index + old_len].fill(true);
                }
                DiffOp::Insert {
                    new_index, new_len, ..
                } => {
                    new_changed[new_index..new_index + new_len].fill(true);
                }
                DiffOp::Replace {
                    old_index,
                    old_len,
                    new_index,
                    new_len,
                } => {
                    old_changed[old_index..old_index + old_len].fill(true);
                    new_changed[new_index..new_index + new_len].fill(true);
                }
            }
        }
        slide_groups(old_lines, &mut old_changed);
        slide_groups(new_lines, &mut new_changed);
        let rows = align(old_lines, &old_changed, new_lines, &new_changed);
        let patch = unified(
            &rows,
            old_lines,
            new_lines,
            old_name,
            new_name,
            context_lines,
        );
        let candidate = ChosenDiff { algorithm, patch };
        if best
            .as_ref()
            .is_none_or(|current| candidate.patch.len() < current.patch.len())
        {
            best = Some(candidate);
        }
    }
    best.filter(|chosen| !chosen.patch.is_empty())
}

/// Move each run of changed lines to where Git would show it.
///
/// When a run's first line equals the line just after it (or its last line
/// the one just before), the run can slide without changing the diff's size:
/// `similar` leaves it wherever its search ended, which in a Cargo.lock
/// splits every stanza across its `[[package]]` header. Like Git, slide as
/// far down as possible, then back up to the lowest spot where the run ends
/// on a blank line. Each shift swaps two equal lines between the changed and
/// unchanged sets, so the unchanged sequence, and with it the pairing with
/// the other side, is untouched.
fn slide_groups(lines: &[&str], changed: &mut [bool]) {
    let len = lines.len();
    let mut start = 0;
    while start < len {
        if !changed[start] {
            start += 1;
            continue;
        }
        let mut end = start;
        while end < len && changed[end] {
            end += 1;
        }
        while end < len && lines[start] == lines[end] {
            changed[start] = false;
            changed[end] = true;
            start += 1;
            end += 1;
            while end < len && changed[end] {
                end += 1;
            }
        }
        let (mut up_start, mut up_end) = (start, end);
        loop {
            if lines[up_end - 1].trim().is_empty() {
                changed[up_end..end].fill(false);
                changed[up_start..up_end].fill(true);
                break;
            }
            let blocked = up_start == 0 || changed[up_start - 1];
            if blocked || lines[up_start - 1] != lines[up_end - 1] {
                break;
            }
            up_start -= 1;
            up_end -= 1;
        }
        start = end;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Row {
    Equal(usize, usize),
    Delete(usize),
    Insert(usize),
}

/// Pair the two sides back up: unchanged lines match in order, and within a
/// change the deletions come before the insertions.
fn align(old: &[&str], old_changed: &[bool], new: &[&str], new_changed: &[bool]) -> Vec<Row> {
    let (mut i, mut j) = (0, 0);
    let mut rows = Vec::with_capacity(old.len().max(new.len()));
    loop {
        if i < old.len() && old_changed[i] {
            rows.push(Row::Delete(i));
            i += 1;
        } else if j < new.len() && new_changed[j] {
            rows.push(Row::Insert(j));
            j += 1;
        } else if i < old.len() && j < new.len() {
            debug_assert_eq!(old[i], new[j], "unchanged lines must pair up");
            rows.push(Row::Equal(i, j));
            i += 1;
            j += 1;
        } else {
            debug_assert!(i == old.len() && j == new.len(), "sides out of step");
            return rows;
        }
    }
}

/// Render rows as a unified patch Git can apply.
fn unified(
    rows: &[Row],
    old: &[&str],
    new: &[&str],
    old_name: &str,
    new_name: &str,
    context: usize,
) -> String {
    let changes: Vec<usize> = (0..rows.len())
        .filter(|&index| !matches!(rows[index], Row::Equal(..)))
        .collect();
    let Some(&first) = changes.first() else {
        return String::new();
    };
    let mut out = format!("--- {old_name}\n+++ {new_name}\n");
    let mut hunk_start = first.saturating_sub(context);
    // Lines of each side ahead of `rows[counted]`, advanced hunk by hunk.
    let (mut before, mut counted) = ((0, 0), 0);
    for (position, &change) in changes.iter().enumerate() {
        let next = changes.get(position + 1);
        if next.is_some_and(|&next| next - change <= 2 * context + 1) {
            continue;
        }
        let end = (change + context + 1).min(rows.len());
        for row in &rows[counted..hunk_start] {
            match row {
                Row::Equal(..) => before = (before.0 + 1, before.1 + 1),
                Row::Delete(_) => before.0 += 1,
                Row::Insert(_) => before.1 += 1,
            }
        }
        counted = hunk_start;
        write_hunk(&mut out, &rows[hunk_start..end], before, old, new);
        if let Some(&next) = next {
            hunk_start = next.saturating_sub(context);
        }
    }
    out
}

/// `old_before`/`new_before` count each side's lines ahead of the hunk.
fn write_hunk(
    out: &mut String,
    rows: &[Row],
    (old_before, new_before): (usize, usize),
    old: &[&str],
    new: &[&str],
) {
    let old_len = rows
        .iter()
        .filter(|row| !matches!(row, Row::Insert(_)))
        .count();
    let new_len = rows
        .iter()
        .filter(|row| !matches!(row, Row::Delete(_)))
        .count();
    let range = |before: usize, len: usize| match len {
        0 => format!("{before},0"),
        1 => format!("{}", before + 1),
        _ => format!("{},{len}", before + 1),
    };
    out.push_str(&format!(
        "@@ -{} +{} @@\n",
        range(old_before, old_len),
        range(new_before, new_len)
    ));
    for row in rows {
        let (sign, line) = match *row {
            Row::Equal(i, _) => (' ', old[i]),
            Row::Delete(i) => ('-', old[i]),
            Row::Insert(j) => ('+', new[j]),
        };
        out.push(sign);
        out.push_str(line);
        if !line.ends_with('\n') {
            out.push_str("\n\\ No newline at end of file\n");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn produces_a_patch_with_file_headers() {
        let chosen = smallest_unified_diff(
            "one\ntwo\n",
            "one\nthree\n",
            "a/file.rs",
            "b/file.rs",
            3,
            Duration::from_secs(1),
        )
        .unwrap();
        assert!(chosen.patch.starts_with("--- a/file.rs\n+++ b/file.rs\n"));
        assert!(chosen.patch.contains("-two\n+three\n"));
    }

    #[test]
    fn expands_tabs_to_the_next_stop_per_line() {
        assert_eq!(
            expand_tabs("+\tif x {\n\t\tfoo();\nab\tc"),
            "+   if x {\n        foo();\nab  c"
        );
        assert_eq!(expand_tabs("no tabs"), "no tabs");
    }

    fn changed_lines(patch: &str, sign: char) -> Vec<&str> {
        patch
            .lines()
            .filter(|line| !line.starts_with("+++") && !line.starts_with("---"))
            .filter_map(|line| line.strip_prefix(sign))
            .collect()
    }

    #[test]
    fn inserted_blocks_slide_to_end_on_a_blank_line_like_git() {
        // Cargo.lock shape: the new block can be aligned two ways. Git shows
        // it as a whole `[[package]]` stanza ending on the blank separator.
        let old = "[[package]]\nname = \"b\"\n\n";
        let new = "[[package]]\nname = \"a\"\n\n[[package]]\nname = \"b\"\n\n";
        let chosen = smallest_unified_diff(old, new, "a/x", "b/x", 3, Duration::from_secs(1));
        let patch = chosen.unwrap().patch;
        assert_eq!(
            changed_lines(&patch, '+'),
            ["[[package]]", "name = \"a\"", ""],
            "{patch}"
        );
        assert!(patch.contains("@@ -1,3 +1,6 @@"), "{patch}");
    }

    #[test]
    fn deleted_blocks_slide_the_same_way() {
        let old = "[[package]]\nname = \"a\"\n\n[[package]]\nname = \"b\"\n\n";
        let new = "[[package]]\nname = \"b\"\n\n";
        let chosen = smallest_unified_diff(old, new, "a/x", "b/x", 3, Duration::from_secs(1));
        let patch = chosen.unwrap().patch;
        assert_eq!(
            changed_lines(&patch, '-'),
            ["[[package]]", "name = \"a\"", ""],
            "{patch}"
        );
    }

    #[test]
    fn a_missing_final_newline_is_marked() {
        let chosen = smallest_unified_diff("a\nb", "a\nc", "a/x", "b/x", 3, Duration::from_secs(1));
        let patch = chosen.unwrap().patch;
        assert!(
            patch.ends_with("-b\n\\ No newline at end of file\n+c\n\\ No newline at end of file\n"),
            "{patch}"
        );
    }

    #[test]
    fn zero_context_insertion_counts_the_lines_before_it() {
        let chosen = smallest_unified_diff(
            "a\nb\nc\n",
            "x\na\nb\ny\nc\n",
            "a/x",
            "b/x",
            0,
            Duration::from_secs(1),
        );
        let patch = chosen.unwrap().patch;
        assert!(patch.contains("@@ -0,0 +1 @@\n+x\n"), "{patch}");
        assert!(patch.contains("@@ -2,0 +4 @@\n+y\n"), "{patch}");
    }

    #[test]
    fn changes_two_contexts_apart_share_one_hunk_like_git() {
        // Two unchanged lines between the edits, context 1: the hunks touch.
        let old = "a\nb\nc\nd\ne\n";
        let new = "A\nb\nc\nD\ne\n";
        let chosen = smallest_unified_diff(old, new, "a/x", "b/x", 1, Duration::from_secs(1));
        let patch = chosen.unwrap().patch;
        assert_eq!(patch.matches("@@ -").count(), 1, "{patch}");
    }

    #[test]
    fn refuses_a_zero_budget() {
        assert_eq!(
            smallest_unified_diff("a", "b", "a", "b", 3, Duration::ZERO),
            None
        );
    }
}
