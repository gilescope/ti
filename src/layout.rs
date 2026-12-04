//! Which diff lines share a display row.
//!
//! A replacement (a run of `-` lines followed by its `+` lines) of more than
//! one line is shown side by side, old left and new right, when every line of
//! it fits in half the pane; everything else, one-line swaps, context and pure
//! insertions or deletions included, keeps the full width. A one-line change
//! that only adds or only removes a bit is merged into one row: the reviewer
//! reads the line once, with just the bit that came or went marked.
//! Indices point into `diff.lines()`.

use crate::render::{added_body, intraline_change_ranges, removed_body};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// One display row of the diff pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Row {
    Full(usize),
    Split {
        old: Option<usize>,
        new: Option<usize>,
    },
    /// `shown` contains all of `hidden` plus the changed bit.
    Merged {
        shown: usize,
        hidden: usize,
    },
}

/// How replacements are laid out; `s` cycles through them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SplitMode {
    /// Side by side only where the whole block fits in half the pane.
    #[default]
    Auto,
    Unified,
    /// Every replacement side by side, long lines truncated.
    Split,
}

impl SplitMode {
    pub fn next(self) -> Self {
        match self {
            Self::Auto => Self::Unified,
            Self::Unified => Self::Split,
            Self::Split => Self::Auto,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "split auto",
            Self::Unified => "unified",
            Self::Split => "split",
        }
    }
}

/// Width of each side of a split row in a pane `width` columns wide; one
/// column between them holds the divider.
pub fn half_widths(width: usize) -> (usize, usize) {
    let left = width.saturating_sub(1) / 2;
    (left, width.saturating_sub(1 + left))
}

pub fn diff_rows(diff: &str, width: usize, mode: SplitMode) -> Vec<Row> {
    let lines: Vec<&str> = diff.lines().collect();
    let (left, right) = half_widths(width);
    let run = |from: usize, body: fn(&str) -> Option<&str>| {
        from + lines[from..]
            .iter()
            .take_while(|line| body(line).is_some())
            .count()
    };
    let mut rows = Vec::with_capacity(lines.len());
    let mut index = 0;
    while index < lines.len() {
        let removed_end = run(index, removed_body);
        let added_end = run(removed_end, added_body);
        let (removed, added) = (index..removed_end, removed_end..added_end);
        if removed.is_empty() || added.is_empty() {
            // Context, header, or a change with nothing to compare against.
            let end = if removed.is_empty() {
                added_end.max(index + 1)
            } else {
                removed_end
            };
            rows.extend((index..end).map(Row::Full));
            index = end;
            continue;
        }
        if mode == SplitMode::Auto
            && let Some((shown, hidden)) = merge(&lines, removed.clone(), added.clone())
        {
            rows.push(Row::Merged { shown, hidden });
            index = added_end;
            continue;
        }
        // The gutter column the renderer puts before each body counts too.
        let fits = |range: std::ops::Range<usize>, half: usize| {
            range.into_iter().all(|i| lines[i][1..].width() < half)
        };
        let split = match mode {
            SplitMode::Unified => false,
            SplitMode::Split => true,
            // A one-line swap reads best stacked: the intraline highlight
            // already lines the two versions up.
            SplitMode::Auto => {
                removed.len().max(added.len()) > 1
                    && fits(removed.clone(), left)
                    && fits(added.clone(), right)
            }
        };
        if split {
            let (old_len, new_len) = (removed.len(), added.len());
            rows.extend((0..old_len.max(new_len)).map(|offset| Row::Split {
                old: (offset < old_len).then_some(removed.start + offset),
                new: (offset < new_len).then_some(added.start + offset),
            }));
        } else {
            rows.extend((removed.start..added_end).map(Row::Full));
        }
        index = added_end;
    }
    debug_assert_eq!(
        rows.iter()
            .map(|row| match row {
                Row::Full(_) => 1,
                Row::Merged { .. } => 2,
                Row::Split { old, new } => usize::from(old.is_some()) + usize::from(new.is_some()),
            })
            .sum::<usize>(),
        lines.len(),
        "every diff line appears exactly once"
    );
    rows
}

/// The text of each display row, one per line: a full row is its diff line,
/// a split row is the old line fitted to the left half, `│`, then the new
/// line fitted to the right. Cursor, scrolling, wrapping and mouse selection
/// all count rows in this text, exactly as they count lines of a plain diff.
pub fn display_text(diff: &str, rows: &[Row], width: usize) -> String {
    let lines: Vec<&str> = diff.lines().collect();
    let (left, right) = half_widths(width);
    let side = |index: Option<usize>| index.map_or("", |index| lines[index]);
    rows.iter()
        .map(|row| match *row {
            Row::Full(index) | Row::Merged { shown: index, .. } => lines[index].to_owned(),
            Row::Split { old, new } => {
                // The right side is cut but not padded: trailing spaces
                // would only end up in copied text.
                format!("{}│{}", fit(side(old), left), cut(side(new), right))
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Fit `text` to exactly `width` columns: pad with spaces, or cut and end
/// with `…` when it is too wide.
pub fn fit(text: &str, width: usize) -> String {
    let mut fitted = cut(text, width);
    let fill = width.saturating_sub(fitted.width());
    fitted.extend(std::iter::repeat_n(' ', fill));
    fitted
}

/// `text` cut to at most `width` columns, ending in `…` when anything went.
pub fn cut(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    let mut kept = String::new();
    let mut used = 0;
    for character in text.chars() {
        let character_width = character.width().unwrap_or(0);
        // Keep one column for the ellipsis.
        if used + character_width + 1 > width {
            break;
        }
        kept.push(character);
        used += character_width;
    }
    if width > 0 {
        kept.push('…');
    }
    kept
}

/// The display row showing diff line `line`.
pub fn row_of_line(rows: &[Row], line: usize) -> Option<usize> {
    rows.iter().position(|row| match *row {
        Row::Full(index) => index == line,
        Row::Merged { shown, hidden } => shown == line || hidden == line,
        Row::Split { old, new } => old == Some(line) || new == Some(line),
    })
}

/// The diff line a display row stands for: the new side of a split row when
/// it has one, as the cursor follows the code being kept.
pub fn line_of_row(rows: &[Row], row: usize) -> Option<usize> {
    match *rows.get(row)? {
        Row::Full(index) | Row::Merged { shown: index, .. } => Some(index),
        Row::Split { old, new } => new.or(old),
    }
}

/// `(shown, hidden)` when a one-line change only inserts or only deletes text.
fn merge(
    lines: &[&str],
    removed: std::ops::Range<usize>,
    added: std::ops::Range<usize>,
) -> Option<(usize, usize)> {
    if removed.len() != 1 || added.len() != 1 {
        return None;
    }
    let (old, new) = (removed.start, added.start);
    match intraline_change_ranges(&lines[old][1..], &lines[new][1..]) {
        (old_ranges, new_ranges) if old_ranges.is_empty() && !new_ranges.is_empty() => {
            Some((new, old))
        }
        (old_ranges, new_ranges) if new_ranges.is_empty() && !old_ranges.is_empty() => {
            Some((old, new))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HUNK: &str =
        "@@ -1,4 +1,5 @@\n ctx\n-old one\n-old two\n+new one\n+new two\n+new three\n tail";

    #[test]
    fn a_replacement_that_fits_is_split_and_padded() {
        assert_eq!(
            diff_rows(HUNK, 80, SplitMode::Auto),
            [
                Row::Full(0),
                Row::Full(1),
                Row::Split {
                    old: Some(2),
                    new: Some(4)
                },
                Row::Split {
                    old: Some(3),
                    new: Some(5)
                },
                Row::Split {
                    old: None,
                    new: Some(6)
                },
                Row::Full(7),
            ]
        );
    }

    #[test]
    fn pure_insertions_and_deletions_stay_full_width() {
        let diff = "@@ -1,2 +1,2 @@\n ctx\n+added\n ctx\n-removed";
        let rows = diff_rows(diff, 80, SplitMode::Auto);
        assert!(
            rows.iter().all(|row| matches!(row, Row::Full(_))),
            "{rows:?}"
        );
        assert_eq!(rows.len(), 5);
    }

    #[test]
    fn a_replacement_too_wide_for_half_the_pane_stays_unified() {
        // "new three" plus its gutter column is 10 wide; halves of 19 are 9.
        let rows = diff_rows(HUNK, 19, SplitMode::Auto);
        assert!(
            rows.iter().all(|row| matches!(row, Row::Full(_))),
            "{rows:?}"
        );
        assert!(matches!(
            diff_rows(HUNK, 21, SplitMode::Auto)[2],
            Row::Split { .. }
        ));
    }

    #[test]
    fn unified_never_splits_and_split_always_does() {
        assert_eq!(
            diff_rows(HUNK, 200, SplitMode::Unified),
            (0..8).map(Row::Full).collect::<Vec<_>>()
        );
        assert!(matches!(
            diff_rows(HUNK, 10, SplitMode::Split)[2],
            Row::Split { .. }
        ));
    }

    #[test]
    fn file_headers_are_not_mistaken_for_changes() {
        let diff = "--- a/x\n+++ b/x\n@@ -1 +1,2 @@\n-a\n+b\n+c";
        let split = |old, new| Row::Split { old, new };
        assert_eq!(
            diff_rows(diff, 80, SplitMode::Auto),
            [
                Row::Full(0),
                Row::Full(1),
                Row::Full(2),
                split(Some(3), Some(4)),
                split(None, Some(5)),
            ]
        );
    }

    #[test]
    fn a_one_line_replacement_stays_stacked_in_auto() {
        // Stacked, the intraline highlight already lines the versions up.
        let diff = "@@ -1 +1 @@\n-let x = 1;\n+let x = 2;";
        let stacked: Vec<_> = (0..3).map(Row::Full).collect();
        assert_eq!(diff_rows(diff, 80, SplitMode::Auto), stacked);
        assert!(matches!(
            diff_rows(diff, 80, SplitMode::Split)[1],
            Row::Split { .. }
        ));
    }

    const TRIMMED: &str = "@@ -1 +1 @@\n-f = [\"proving\", \"test-utilities\"]\n+f = [\"proving\"]";

    #[test]
    fn a_one_line_pure_deletion_or_insertion_merges_into_one_row() {
        // Only a bit went (or came): show the longer line once, change marked inside it.
        assert_eq!(
            diff_rows(TRIMMED, 80, SplitMode::Auto),
            [
                Row::Full(0),
                Row::Merged {
                    shown: 1,
                    hidden: 2
                }
            ]
        );
        let grown = "@@ -1 +1 @@\n-w = { x = true }\n+w = { x = true, o = true }";
        assert_eq!(
            diff_rows(grown, 80, SplitMode::Auto),
            [
                Row::Full(0),
                Row::Merged {
                    shown: 2,
                    hidden: 1
                }
            ]
        );
        assert_eq!(
            display_text(grown, &diff_rows(grown, 80, SplitMode::Auto), 80)
                .lines()
                .nth(1),
            Some("+w = { x = true, o = true }")
        );
        assert_eq!(
            diff_rows(TRIMMED, 80, SplitMode::Unified),
            (0..3).map(Row::Full).collect::<Vec<_>>()
        );
        let rows = diff_rows(TRIMMED, 80, SplitMode::Auto);
        assert_eq!(row_of_line(&rows, 2), Some(1));
        assert_eq!(line_of_row(&rows, 1), Some(1));
    }

    #[test]
    fn split_rows_render_old_left_and_new_right_of_a_divider() {
        let rows = diff_rows(HUNK, 21, SplitMode::Auto);
        let text = display_text(HUNK, &rows, 21);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), rows.len());
        assert_eq!(lines[1], " ctx");
        assert_eq!(lines[2], "-old one  │+new one");
        assert_eq!(lines[4], "          │+new three");
        assert_eq!(lines[5], " tail");
    }

    #[test]
    fn fit_pads_or_cuts_by_display_width() {
        assert_eq!(fit("ab", 4), "ab  ");
        assert_eq!(fit("abcdef", 4), "abc…");
        assert_eq!(
            fit("日本語", 4),
            "日… ",
            "a wide char that would overflow is dropped, then padded"
        );
        assert_eq!(fit("anything", 0), "");
    }

    #[test]
    fn rows_and_lines_map_both_ways() {
        let rows = diff_rows(HUNK, 80, SplitMode::Auto);
        assert_eq!(row_of_line(&rows, 2), Some(2));
        assert_eq!(row_of_line(&rows, 4), Some(2));
        assert_eq!(row_of_line(&rows, 6), Some(4));
        assert_eq!(row_of_line(&rows, 7), Some(5));
        assert_eq!(line_of_row(&rows, 2), Some(4));
        assert_eq!(line_of_row(&rows, 5), Some(7));
        assert_eq!(line_of_row(&rows, 9), None);
    }

    #[test]
    fn halves_leave_one_column_for_the_divider() {
        assert_eq!(half_widths(21), (10, 10));
        assert_eq!(half_widths(20), (9, 10));
    }
}
