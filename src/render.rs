use crate::app::{App, Pane, TreeItem, hunk_line_numbers};
use crate::layout::{Row, half_widths};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Paragraph, Wrap},
};
use similar::{ChangeTag, TextDiff};
use std::ops::Range;
use tree_sitter_highlight::{Highlight, HighlightConfiguration, HighlightEvent, Highlighter};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const HIGHLIGHT_NAMES: &[&str] = &[
    "attribute",
    "comment",
    "constant",
    "constant.builtin",
    "constructor",
    "embedded",
    "function",
    "function.builtin",
    "keyword",
    "number",
    "operator",
    "property",
    "punctuation",
    "punctuation.bracket",
    "punctuation.delimiter",
    "string",
    "string.escape",
    "tag",
    "text.emphasis",
    "text.literal",
    "text.reference",
    "text.strong",
    "text.title",
    "text.uri",
    "type",
    "type.builtin",
    "variable",
    "variable.builtin",
];

// Cyberdyne 2077-inspired phosphor palette. Markers and glyphs carry meaning
// too, so the diff remains usable in monochrome terminals.
const STRUCTURAL: Color = Color::Rgb(26, 127, 193);
const AMBER: Color = Color::Rgb(255, 176, 0);
const CRIMSON: Color = Color::Rgb(178, 24, 95);
const LIVE_GREEN: Color = Color::Rgb(0, 255, 65);
const BODY: Color = Color::Rgb(200, 208, 220);
const MUTED: Color = Color::Rgb(138, 150, 166);
const NEAR_BLACK: Color = Color::Rgb(13, 2, 8);
/// The file list's selection while the diff has focus: STRUCTURAL at half
/// strength, so the open file stays marked without competing for the eye.
const RESTING_SELECTION: Color = Color::Rgb(13, 64, 97);
const ADDED_BACKGROUND: Color = Color::Rgb(0, 48, 24);
const REMOVED_BACKGROUND: Color = Color::Rgb(61, 10, 25);
const ADDED_CHANGE_BACKGROUND: Color = Color::Rgb(0, 111, 50);
/// The blank side of an uneven split row: "nothing here", quieter than red or green.
const EMPTY_SIDE_BACKGROUND: Color = Color::Rgb(26, 28, 34);
const REMOVED_CHANGE_BACKGROUND: Color = Color::Rgb(125, 27, 53);
const ADDED_FOREGROUND: Color = Color::Rgb(191, 255, 205);
const REMOVED_FOREGROUND: Color = Color::Rgb(255, 205, 218);
const REVIEW_KEYWORD: Color = Color::Rgb(255, 232, 164);
const REVIEW_FUNCTION: Color = Color::Rgb(190, 230, 255);
const REVIEW_TYPE: Color = Color::Rgb(255, 220, 176);
const REVIEW_CONSTANT: Color = Color::Rgb(196, 255, 210);
const REVIEW_COMMENT: Color = Color::Rgb(205, 216, 229);

const LEAN_HIGHLIGHTS_QUERY: &str = r#"
(comment) @comment
(string) @string
(number) @number
(identifier) @variable
[
  "abbrev" "axiom" "by" "class" "def" "do" "else" "end" "example"
  "extern" "if" "import" "inductive" "instance" "let" "macro" "match"
  "namespace" "open" "private" "protected" "structure" "syntax" "theorem"
  "universe" "variable" "where" "with" "fun" "forall" "have" "show"
  "rfl" "simp" "exact" "apply" "intro" "cases" "constructor"
] @keyword
"#;

pub fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(app.tree_width(area.width)),
            Constraint::Min(0),
        ])
        .split(area);
    draw_tree(frame, app, columns[0]);
    draw_diff(frame, app, columns[1]);
}

/// A commit row in the file list: a green `+` gutter when unpushed, the
/// fold marker, the subject, its `+a −r` line counts and a bar scaled to the
/// branch's `largest` commit, padded or cut to exactly `width` columns.
pub fn commit_row(
    commit: &crate::git::BranchCommit,
    largest: usize,
    expanded: bool,
    width: usize,
) -> Line<'static> {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let size = commit.added + commit.removed;
    let stats = [(commit.added, '+'), (commit.removed, '−')]
        .iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, sign)| format!("{sign}{count}"))
        .collect::<Vec<_>>()
        .join(" ");
    let bar = match size {
        0 => ' ',
        _ => BARS[(size * BARS.len()).div_ceil(largest.max(size)) - 1],
    };
    let (gutter, colour) = if commit.pushed {
        (' ', BODY)
    } else {
        ('+', LIVE_GREEN)
    };
    let marker = if expanded { '▾' } else { '▸' };
    let stats = format!(" {stats}");
    let room = width.saturating_sub(3 + stats.width() + 2);
    Line::from(vec![
        Span::styled(format!("{gutter}{marker} "), Style::default().fg(colour)),
        Span::styled(
            fit_text(&commit.commit.subject, room),
            Style::default().fg(colour),
        ),
        Span::styled(stats, Style::default().fg(MUTED)),
        Span::styled(format!(" {bar}"), Style::default().fg(STRUCTURAL)),
    ])
}

/// `text` cut to `width` columns with a trailing `…`, or padded to it.
fn fit_text(text: &str, width: usize) -> String {
    if text.width() <= width {
        return format!("{text}{}", " ".repeat(width - text.width()));
    }
    let mut out = String::new();
    let mut used = 0;
    for character in text.chars() {
        let char_width = character.width().unwrap_or(0);
        if used + char_width + 1 > width {
            break;
        }
        out.push(character);
        used += char_width;
    }
    out.push('…');
    format!("{out}{}", " ".repeat(width.saturating_sub(used + 1)))
}

/// The selected file-list row: bright when the list has focus, dimmed (but
/// still shown) while the diff does.
fn selection_style(focused: bool) -> Style {
    if focused {
        Style::default()
            .fg(NEAR_BLACK)
            .bg(STRUCTURAL)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(BODY).bg(RESTING_SELECTION)
    }
}

fn draw_tree(frame: &mut Frame, app: &App, area: Rect) {
    let viewport_height = usize::from(area.height.saturating_sub(2)).max(1);
    let first_visible = app.tree_first_visible(viewport_height);
    let lines = app
        .items
        .iter()
        .enumerate()
        .skip(first_visible)
        .take(viewport_height)
        .map(|(index, item)| {
            let selected = index == app.selected;
            let prefix = "  ".repeat(item.depth());
            let mut spans = match item {
                TreeItem::Group { expanded, .. } => {
                    let marker = if *expanded { "▾ " } else { "▸ " };
                    vec![Span::styled(
                        format!("{prefix}{marker}{}", item.label()),
                        Style::default().fg(STRUCTURAL),
                    )]
                }
                TreeItem::Commit { offset, expanded } => app
                    .branch_commits()
                    .get(*offset)
                    .map(|commit| {
                        let largest = app
                            .branch_commits()
                            .iter()
                            .map(|c| c.added + c.removed)
                            .max()
                            .unwrap_or(0);
                        let width = usize::from(area.width.saturating_sub(2));
                        commit_row(commit, largest, *expanded, width).spans
                    })
                    .unwrap_or_default(),
                TreeItem::File { change, .. } => {
                    let mut spans = vec![Span::raw(prefix)];
                    spans.extend(file_row(change));
                    spans
                }
            };
            if selected {
                let style = selection_style(app.focused_pane == Pane::Tree);
                for span in &mut spans {
                    span.style = style;
                }
            }
            Line::from(spans)
        })
        .collect::<Vec<_>>();
    let title = format!(" Changes · {} ", app.repository.root().display());
    let border_style = if app.focused_pane == Pane::Tree {
        Style::default().fg(STRUCTURAL)
    } else {
        Style::default()
    };
    frame.render_widget(
        Paragraph::new(Text::from(lines)).block(
            Block::default()
                .borders(Borders::ALL)
                .title(title)
                .title_bottom(Line::from(app.commit_footer()).right_aligned())
                .border_style(border_style),
        ),
        area,
    );
}

/// Git's own status letter, as `tig status` shows it: `A` added, `M`
/// modified, `D` deleted, `R` renamed, `?` untracked.
fn tree_marker(change: &crate::git::Change) -> String {
    format!("{} ", change.status)
}

/// One file row: only the status letter carries colour, as in tig, so a
/// screenful of files does not become a wall of one hue. The directory is
/// dimmed so the file name stands out at the end of a long path.
fn file_row(change: &crate::git::Change) -> Vec<Span<'static>> {
    let letter = match change.status {
        'A' => LIVE_GREEN,
        'D' | 'U' => CRIMSON,
        'R' | 'C' => STRUCTURAL,
        '?' => MUTED,
        _ => AMBER,
    };
    let path = change.path.to_string_lossy().into_owned();
    let split = path.rfind('/').map_or(0, |slash| slash + 1);
    let mut spans = vec![Span::styled(
        tree_marker(change),
        Style::default().fg(letter),
    )];
    if split > 0 {
        spans.push(Span::styled(
            path[..split].to_owned(),
            Style::default().fg(MUTED),
        ));
    }
    spans.push(Span::styled(
        path[split..].to_owned(),
        Style::default().fg(BODY),
    ));
    spans
}

fn draw_diff(frame: &mut Frame, app: &mut App, area: Rect) {
    let title = match app.selected_change() {
        Some(change) => {
            let hunk_count = hunk_line_numbers(&app.diff).len();
            let hunk = if hunk_count > 0 {
                format!(" · hunk {}/{}", app.selected_hunk + 1, hunk_count)
            } else {
                String::new()
            };
            let mode = if app.file_view {
                "FILE".to_owned()
            } else if change.kind == crate::git::ChangeKind::LastCommit {
                app.commit_view_label()
            } else {
                change.kind.label().to_owned()
            };
            let layout = if app.file_view {
                String::new()
            } else {
                format!(" · {}", app.split_mode.label())
            };
            format!(
                " {} · {}{} · ctx {}{layout} ",
                mode,
                change.path.display(),
                hunk,
                app.context_lines
            )
        }
        None if app.message_view => " COMMIT MESSAGE ".to_owned(),
        None => " Diff ".to_owned(),
    };
    let viewport_width = usize::from(area.width.saturating_sub(2));
    app.fit_to_width(viewport_width);
    let lines = if app.preview_pending() {
        vec![Line::from(Span::styled(
            " waiting for selection to settle… ",
            Style::default().fg(MUTED),
        ))]
    } else if app.file_view {
        app.rendered_file.clone()
    } else if app.split_active() {
        compose_rows(&app.diff_rows, &app.rendered_diff, viewport_width)
    } else {
        app.rendered_diff.clone()
    };
    let viewport_height = usize::from(area.height.saturating_sub(2));
    let visual_rows = lines
        .iter()
        .map(|line| visual_rows_for_width(line.width(), app.wrap_lines, viewport_width))
        .sum::<usize>();
    app.set_diff_viewport(
        visual_rows
            .saturating_sub(viewport_height)
            .min(usize::from(u16::MAX)) as u16,
        area.height.saturating_sub(2),
    );
    let border_style = if app.focused_pane == Pane::Diff {
        Style::default().fg(STRUCTURAL)
    } else {
        Style::default()
    };
    paint_diff_line_backgrounds(frame, app, area);
    let wrap_hint = if app.wrap_lines { "unwrap" } else { "wrap" };
    let mut paragraph = Paragraph::new(Text::from(lines)).scroll((app.diff_scroll, 0));
    if app.wrap_lines {
        paragraph = paragraph.wrap(Wrap { trim: false });
    }
    let paragraph = paragraph
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(title)
                .title_bottom(
                    Line::from(
                        format!(
                            " q quit · ← tree · ↑↓ current line · j/k hunks · +/- context · v file/diff · w {wrap_hint} · s split · u toggle stage "
                        ),
                    )
                    .right_aligned(),
                )
                .border_style(border_style),
        );
    frame.render_widget(paragraph, area);
    paint_copy_selection(frame, app, area);
    if app.focused_pane == Pane::Diff && area.width > 2 && area.height > 2 {
        frame.buffer_mut().set_style(
            Rect::new(
                area.x + 1,
                area.y + 1 + app.diff_cursor.saturating_sub(app.diff_scroll),
                area.width - 2,
                1,
            ),
            Style::default().bg(STRUCTURAL),
        );
    }
}

fn paint_diff_line_backgrounds(frame: &mut Frame, app: &App, area: Rect) {
    if app.preview_pending()
        || app.file_view
        || app.message_view
        || area.width < 3
        || area.height < 3
    {
        return;
    }
    let content = Rect::new(
        area.x + 1,
        area.y + 1,
        area.width.saturating_sub(2),
        area.height.saturating_sub(2),
    );
    if content.width == 0 || content.height == 0 {
        return;
    }
    let first_row = usize::from(app.diff_scroll);
    let last_row = first_row + usize::from(content.height);
    let width = usize::from(content.width);
    let (left, _) = half_widths(app.layout_width());
    let diff_lines: Vec<&str> = app.diff.lines().collect();
    let background = |index: Option<usize>| {
        index.map_or(Some(EMPTY_SIDE_BACKGROUND), |index| {
            diff_lines
                .get(index)
                .copied()
                .and_then(diff_line_background)
        })
    };
    let mut row = 0;
    for (layout_row, shown) in app
        .diff_rows
        .iter()
        .zip(app.displayed_contents().split('\n'))
    {
        let rows = visual_rows(shown, app.wrap_lines, width);
        let visible_start = row.max(first_row);
        let visible_end = row.saturating_add(rows).min(last_row);
        if visible_start < visible_end {
            let y = content.y + (visible_start - first_row) as u16;
            let height = (visible_end - visible_start) as u16;
            // (first column, width, colour) for each painted stretch.
            let stretches = match *layout_row {
                Row::Full(index) => vec![(0, width, background(Some(index)))],
                // Reads as context: only the changed bit is coloured.
                Row::Merged { .. } => Vec::new(),
                Row::Split { old, new } => vec![
                    (0, left, background(old)),
                    (left + 1, width.saturating_sub(left + 1), background(new)),
                ],
            };
            for (from, span, colour) in stretches {
                let Some(colour) = colour else { continue };
                let rect = Rect::new(content.x + from as u16, y, span as u16, height);
                frame
                    .buffer_mut()
                    .set_style(rect.intersection(content), Style::default().bg(colour));
            }
        }
        row = row.saturating_add(rows);
        if row >= last_row {
            break;
        }
    }
}

fn paint_copy_selection(frame: &mut Frame, app: &App, area: Rect) {
    let Some((start, end)) = app.copy_selection() else {
        return;
    };
    if app.preview_pending() || area.width < 3 || area.height < 3 {
        return;
    }
    let content = Rect::new(area.x + 1, area.y + 1, area.width - 2, area.height - 2);
    let width = usize::from(content.width);
    let (start_row, start_col, end_row, end_col) =
        selection_span(app.displayed_contents(), app.wrap_lines, width, start, end);
    let first_visible = usize::from(app.diff_scroll);
    let last_visible = first_visible + usize::from(content.height);
    for row in start_row.max(first_visible)..=end_row.min(last_visible.saturating_sub(1)) {
        let from = if row == start_row { start_col } else { 0 };
        let to = if row == end_row { end_col } else { width };
        let (from, to) = (from.min(width), to.min(width));
        if from >= to {
            continue;
        }
        frame.buffer_mut().set_style(
            Rect::new(
                content.x + from as u16,
                content.y + (row - first_visible) as u16,
                (to - from) as u16,
                1,
            ),
            Style::default().add_modifier(Modifier::REVERSED),
        );
    }
}

/// Maps `(line, byte)` selection ends onto `(start_row, start_col, end_row, end_col)`
/// in visual rows, accounting for soft wrapping at `width` columns.
fn selection_span(
    contents: &str,
    wrapping: bool,
    width: usize,
    start: (usize, usize),
    end: (usize, usize),
) -> (usize, usize, usize, usize) {
    let width = width.max(1);
    let mut row = 0;
    let mut span = (0, 0, 0, 0);
    for (line, text) in contents.split('\n').enumerate() {
        let position = |byte: usize| {
            let column = UnicodeWidthStr::width(text.get(..byte).unwrap_or(text));
            if wrapping {
                (row + column / width, column % width)
            } else {
                (row, column)
            }
        };
        if line == start.0 {
            (span.0, span.1) = position(start.1);
        }
        if line == end.0 {
            (span.2, span.3) = position(end.1);
            break;
        }
        row += visual_rows(text, wrapping, width);
    }
    span
}

fn visual_rows(line: &str, wrapping: bool, width: usize) -> usize {
    visual_rows_for_width(UnicodeWidthStr::width(line), wrapping, width)
}

fn visual_rows_for_width(line_width: usize, wrapping: bool, width: usize) -> usize {
    if !wrapping {
        return 1;
    }
    line_width.max(1).div_ceil(width.max(1))
}

/// Display lines for `rows`: full rows are their highlighted diff line; a
/// split row is the old line fitted to the left half, a divider, and the new
/// line cut to the right half. Widths match `layout::display_text`.
pub fn compose_rows(rows: &[Row], lines: &[Line<'static>], width: usize) -> Vec<Line<'static>> {
    let (left, right) = half_widths(width);
    let side = |index: Option<usize>| index.and_then(|index| lines.get(index));
    rows.iter()
        .map(|row| match *row {
            Row::Full(index) => lines.get(index).cloned().unwrap_or_default(),
            Row::Merged { shown, .. } => lines.get(shown).map(merged_line).unwrap_or_default(),
            Row::Split { old, new } => {
                let mut spans = side(old).map_or_else(Vec::new, |line| cut_spans(line, left));
                let used: usize = spans.iter().map(Span::width).sum();
                spans.push(Span::raw(" ".repeat(left.saturating_sub(used))));
                spans.push(Span::styled("│", Style::default().fg(MUTED)));
                if let Some(line) = side(new) {
                    spans.extend(cut_spans(line, right));
                }
                Line::from(spans)
            }
        })
        .collect()
}

/// `line` restyled as context, keeping only its intraline mark; a deleted bit
/// is also struck through, so it reads as gone without relying on colour.
fn merged_line(line: &Line<'static>) -> Line<'static> {
    let restyle = |span: &Span<'static>| {
        let mut style = span.style;
        if [Some(ADDED_BACKGROUND), Some(REMOVED_BACKGROUND)].contains(&style.bg) {
            style = style.remove_modifier(Modifier::BOLD);
            style.bg = None;
        }
        if style.bg == Some(REMOVED_CHANGE_BACKGROUND) {
            style = style.add_modifier(Modifier::CROSSED_OUT);
        }
        if [Some(ADDED_FOREGROUND), Some(REMOVED_FOREGROUND)].contains(&style.fg) {
            style.fg = Some(BODY);
        }
        Span::styled(span.content.clone(), style)
    };
    Line::from(line.spans.iter().map(restyle).collect::<Vec<_>>())
}

/// `line`'s spans cut to `width` columns, styles kept; the same rule as
/// `layout::cut`, so the ellipsis lands where the cursor maths expects it.
fn cut_spans(line: &Line<'static>, width: usize) -> Vec<Span<'static>> {
    if line.width() <= width {
        return line.spans.clone();
    }
    let mut spans = Vec::new();
    let mut used = 0;
    'spans: for span in &line.spans {
        let mut kept = String::new();
        for character in span.content.chars() {
            let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
            if used + character_width + 1 > width {
                kept.push('…');
                spans.push(Span::styled(kept, span.style));
                break 'spans;
            }
            kept.push(character);
            used += character_width;
        }
        spans.push(Span::styled(kept, span.style));
    }
    spans
}

fn diff_line_background(line: &str) -> Option<Color> {
    if added_body(line).is_some() {
        Some(ADDED_BACKGROUND)
    } else if removed_body(line).is_some() {
        Some(REMOVED_BACKGROUND)
    } else {
        None
    }
}

pub fn highlighted_diff(diff: &str, extension: Option<&str>) -> Vec<Line<'static>> {
    let config = configured_highlighter(extension);
    let mut highlighter = Highlighter::new();
    let lines = diff.lines().collect::<Vec<_>>();
    let intraline_ranges = paired_intraline_ranges(&lines);
    let markdown = matches!(extension, Some("md" | "markdown"));
    let mut common_fence = MarkdownFence::default();
    let mut added_fence = MarkdownFence::default();
    let mut removed_fence = MarkdownFence::default();
    lines
        .iter()
        .zip(intraline_ranges)
        .map(|(line, ranges)| {
            let fence_language = if markdown {
                markdown_fence_language_for_diff_line(
                    line,
                    &mut common_fence,
                    &mut added_fence,
                    &mut removed_fence,
                )
            } else {
                None
            };
            highlight_diff_line(
                line,
                extension,
                config.as_ref(),
                &mut highlighter,
                ranges.as_deref(),
                fence_language.as_deref(),
            )
        })
        .collect()
}

pub fn highlighted_file(file: &str, extension: Option<&str>) -> Vec<Line<'static>> {
    let config = configured_highlighter(extension);
    let mut highlighter = Highlighter::new();
    let markdown = matches!(extension, Some("md" | "markdown"));
    let mut fence = MarkdownFence::default();
    file.lines()
        .map(|line| {
            let fence_language = markdown
                .then(|| fence.code_language_for_line(line))
                .flatten();
            let fallback = Style::default().fg(BODY);
            let spans = if markdown && line.trim_start().starts_with('#') {
                styled_source_range(line, 0, line.len(), syntax_style("text.title"), &[], None)
            } else {
                highlight_source(
                    line,
                    config.as_ref(),
                    &mut highlighter,
                    fallback,
                    &[],
                    None,
                    fence_language.as_deref(),
                )
            };
            Line::from(spans)
        })
        .collect()
}

fn highlight_diff_line(
    line: &str,
    extension: Option<&str>,
    config: Option<&HighlightConfiguration>,
    highlighter: &mut Highlighter,
    intraline_ranges: Option<&[Range<usize>]>,
    fence_language: Option<&str>,
) -> Line<'static> {
    let markdown = matches!(extension, Some("md" | "markdown"));
    let (prefix, body, base, changed_background) =
        if line.starts_with("+++") || line.starts_with("---") {
            (
                "",
                line,
                Style::default().fg(STRUCTURAL).add_modifier(Modifier::BOLD),
                None,
            )
        } else if let Some(body) = line.strip_prefix('+') {
            (
                " ",
                body,
                Style::default()
                    .fg(if markdown { BODY } else { ADDED_FOREGROUND })
                    .bg(ADDED_BACKGROUND)
                    .add_modifier(Modifier::BOLD),
                Some(ADDED_CHANGE_BACKGROUND),
            )
        } else if let Some(body) = line.strip_prefix('-') {
            (
                " ",
                body,
                Style::default()
                    .fg(if markdown { BODY } else { REMOVED_FOREGROUND })
                    .bg(REMOVED_BACKGROUND)
                    .add_modifier(Modifier::BOLD),
                Some(REMOVED_CHANGE_BACKGROUND),
            )
        } else if line.starts_with("@@") {
            (
                "",
                line,
                Style::default().fg(STRUCTURAL).add_modifier(Modifier::BOLD),
                None,
            )
        } else if line.starts_with("diff ") || line.starts_with("index ") {
            ("", line, Style::default().fg(MUTED), None)
        } else {
            (
                " ",
                line.strip_prefix(' ').unwrap_or(line),
                Style::default().fg(BODY),
                None,
            )
        };
    let mut spans = vec![Span::styled(prefix.to_owned(), base)];
    if markdown && body.trim_start().starts_with('#') {
        spans.extend(styled_source_range(
            body,
            0,
            body.len(),
            syntax_style("text.title"),
            intraline_ranges.unwrap_or_default(),
            changed_background,
        ));
    } else {
        spans.extend(highlight_source(
            body,
            config,
            highlighter,
            base,
            intraline_ranges.unwrap_or_default(),
            changed_background,
            fence_language,
        ));
    }
    Line::from(spans)
}

fn highlight_source(
    source: &str,
    config: Option<&HighlightConfiguration>,
    highlighter: &mut Highlighter,
    fallback: Style,
    intraline_ranges: &[Range<usize>],
    changed_background: Option<Color>,
    fence_language: Option<&str>,
) -> Vec<Span<'static>> {
    if let Some(language) = fence_language {
        if is_shell(language) {
            return highlight_shell_source(source, fallback, intraline_ranges, changed_background);
        }
        let fence_config = configured_highlighter(Some(language));
        let mut fence_highlighter = Highlighter::new();
        return highlight_source(
            source,
            fence_config.as_ref(),
            &mut fence_highlighter,
            fallback,
            intraline_ranges,
            changed_background,
            None,
        );
    }
    let Some(config) = config else {
        return styled_source_range(
            source,
            0,
            source.len(),
            fallback,
            intraline_ranges,
            changed_background,
        );
    };
    let Ok(events) = highlighter.highlight(config, source.as_bytes(), None, |_| None) else {
        return styled_source_range(
            source,
            0,
            source.len(),
            fallback,
            intraline_ranges,
            changed_background,
        );
    };
    let mut current = fallback;
    let mut spans = Vec::new();
    for event in events.flatten() {
        match event {
            HighlightEvent::HighlightStart(Highlight(index)) => {
                current = syntax_style(HIGHLIGHT_NAMES[index])
            }
            HighlightEvent::HighlightEnd => current = fallback,
            HighlightEvent::Source { start, end } => spans.extend(styled_source_range(
                source,
                start,
                end,
                merge_background(current, fallback),
                intraline_ranges,
                changed_background,
            )),
        }
    }
    if spans.is_empty() {
        spans.extend(styled_source_range(
            source,
            0,
            source.len(),
            fallback,
            intraline_ranges,
            changed_background,
        ));
    }
    spans
}

#[derive(Clone, Default)]
struct MarkdownFence {
    marker: Option<char>,
    language: Option<String>,
}

impl MarkdownFence {
    fn code_language_for_line(&mut self, line: &str) -> Option<String> {
        let trimmed = line.trim_start();
        if let Some((marker, remainder)) = fence_marker(trimmed) {
            if self.marker == Some(marker) {
                *self = Self::default();
            } else if self.marker.is_none() {
                self.marker = Some(marker);
                self.language = fence_extension(remainder).map(str::to_owned);
            }
            return None;
        }
        self.language.clone()
    }
}

fn markdown_fence_language_for_diff_line(
    line: &str,
    common: &mut MarkdownFence,
    added: &mut MarkdownFence,
    removed: &mut MarkdownFence,
) -> Option<String> {
    if let Some(body) = added_body(line) {
        return added.code_language_for_line(body);
    }
    if let Some(body) = removed_body(line) {
        return removed.code_language_for_line(body);
    }
    if line.starts_with("+++") || line.starts_with("---") {
        return None;
    }
    let language = common.code_language_for_line(line.strip_prefix(' ').unwrap_or(line));
    *added = common.clone();
    *removed = common.clone();
    language
}

fn fence_marker(line: &str) -> Option<(char, &str)> {
    let marker = line.chars().next()?;
    if marker != '`' && marker != '~' {
        return None;
    }
    let marker_width = marker.len_utf8();
    let run = line
        .chars()
        .take_while(|character| *character == marker)
        .count();
    (run >= 3).then_some((marker, &line[run * marker_width..]))
}

fn fence_extension(remainder: &str) -> Option<&'static str> {
    match remainder
        .split_whitespace()
        .next()?
        .to_ascii_lowercase()
        .as_str()
    {
        "sh" | "bash" | "zsh" | "shell" | "console" => Some("sh"),
        "rust" | "rs" => Some("rs"),
        "toml" => Some("toml"),
        "javascript" | "js" | "node" => Some("js"),
        "typescript" | "ts" => Some("ts"),
        "tsx" => Some("tsx"),
        "json" | "jsonc" => Some("json"),
        "lean" | "lean4" => Some("lean"),
        "markdown" | "md" => Some("md"),
        _ => None,
    }
}

fn is_shell(language: &str) -> bool {
    language == "sh"
}

fn highlight_shell_source(
    source: &str,
    fallback: Style,
    intraline_ranges: &[Range<usize>],
    changed_background: Option<Color>,
) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut index = 0;
    while index < source.len() {
        let remaining = &source[index..];
        if remaining.starts_with('#') {
            spans.extend(styled_source_range(
                source,
                index,
                source.len(),
                syntax_style("comment"),
                intraline_ranges,
                changed_background,
            ));
            break;
        }
        let character = remaining.chars().next().expect("non-empty slice");
        if character.is_whitespace() {
            let end = index + character.len_utf8();
            spans.extend(styled_source_range(
                source,
                index,
                end,
                fallback,
                intraline_ranges,
                changed_background,
            ));
            index = end;
            continue;
        }
        if character == '\'' || character == '"' {
            let end = remaining[character.len_utf8()..]
                .find(character)
                .map(|offset| index + character.len_utf8() + offset + character.len_utf8())
                .unwrap_or(source.len());
            spans.extend(styled_source_range(
                source,
                index,
                end,
                syntax_style("string"),
                intraline_ranges,
                changed_background,
            ));
            index = end;
            continue;
        }
        let end = source[index..]
            .find(char::is_whitespace)
            .map(|offset| index + offset)
            .unwrap_or(source.len());
        let token = &source[index..end];
        let style = if matches!(
            token,
            "if" | "then"
                | "fi"
                | "for"
                | "in"
                | "do"
                | "done"
                | "case"
                | "esac"
                | "while"
                | "function"
        ) {
            syntax_style("keyword")
        } else if token.starts_with('$') {
            syntax_style("constant")
        } else if token.contains('=') {
            fallback
        } else {
            syntax_style("function")
        };
        spans.extend(styled_source_range(
            source,
            index,
            end,
            style,
            intraline_ranges,
            changed_background,
        ));
        index = end;
    }
    spans
}

fn styled_source_range(
    source: &str,
    start: usize,
    end: usize,
    style: Style,
    intraline_ranges: &[Range<usize>],
    changed_background: Option<Color>,
) -> Vec<Span<'static>> {
    let mut boundaries = vec![start, end];
    for range in intraline_ranges {
        if range.start < end && range.end > start {
            boundaries.push(range.start.max(start));
            boundaries.push(range.end.min(end));
        }
    }
    boundaries.sort_unstable();
    boundaries.dedup();
    boundaries
        .windows(2)
        .filter_map(|window| {
            let range = window[0]..window[1];
            (!range.is_empty()).then(|| {
                let changed = intraline_ranges
                    .iter()
                    .any(|candidate| candidate.start <= range.start && candidate.end >= range.end);
                let style = if changed {
                    changed_background.map_or(style, |background| style.bg(background))
                } else {
                    style
                };
                Span::styled(source[range].to_owned(), style)
            })
        })
        .collect()
}

fn paired_intraline_ranges(lines: &[&str]) -> Vec<Option<Vec<Range<usize>>>> {
    let mut result = vec![None; lines.len()];
    let mut index = 0;
    while index < lines.len() {
        if removed_body(lines[index]).is_none() {
            index += 1;
            continue;
        }
        let removed_start = index;
        while lines
            .get(index)
            .and_then(|line| removed_body(line))
            .is_some()
        {
            index += 1;
        }
        let removed_end = index;
        let added_start = index;
        while lines.get(index).and_then(|line| added_body(line)).is_some() {
            index += 1;
        }
        let added_end = index;
        if added_start == added_end {
            continue;
        }
        for offset in 0..(removed_end - removed_start).min(added_end - added_start) {
            let old_index = removed_start + offset;
            let new_index = added_start + offset;
            let (old_ranges, new_ranges) = intraline_change_ranges(
                removed_body(lines[old_index]).expect("checked removal line"),
                added_body(lines[new_index]).expect("checked addition line"),
            );
            result[old_index] = Some(old_ranges);
            result[new_index] = Some(new_ranges);
        }
    }
    result
}

pub(crate) fn removed_body(line: &str) -> Option<&str> {
    (!line.starts_with("---"))
        .then(|| line.strip_prefix('-'))
        .flatten()
}

pub(crate) fn added_body(line: &str) -> Option<&str> {
    (!line.starts_with("+++"))
        .then(|| line.strip_prefix('+'))
        .flatten()
}

pub(crate) fn intraline_change_ranges(
    old: &str,
    new: &str,
) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    let mut old_ranges = Vec::new();
    let mut new_ranges = Vec::new();
    let mut old_offset = 0;
    let mut new_offset = 0;
    // Pending delete/insert runs of one replacement, trimmed together below.
    let mut deleted: Option<Range<usize>> = None;
    let mut inserted: Option<Range<usize>> = None;
    let mut flush = |deleted: &mut Option<Range<usize>>, inserted: &mut Option<Range<usize>>| {
        let (old_range, new_range) = match (deleted.take(), inserted.take()) {
            (Some(old_range), Some(new_range)) => trim_common_ends(
                &old[old_range.clone()],
                &new[new_range.clone()],
                old_range,
                new_range,
            ),
            (old_range, new_range) => (old_range, new_range),
        };
        old_range
            .into_iter()
            .for_each(|range| push_range(&mut old_ranges, range));
        new_range
            .into_iter()
            .for_each(|range| push_range(&mut new_ranges, range));
    };
    // Word tokens avoid ambiguous character-level alignments around repeated
    // punctuation (for example Rust argument lists), which otherwise paint a
    // shifted region rather than the inserted argument.
    let (old_tokens, new_tokens) = (tokens(old), tokens(new));
    let diff = TextDiff::configure().diff_slices(&old_tokens, &new_tokens);
    let mut changes: Vec<_> = diff
        .iter_all_changes()
        .map(|change| (change.tag(), change.value()))
        .collect();
    slide_runs(&mut changes);
    if !related(&changes) {
        return (old_ranges, new_ranges);
    }
    for (tag, value) in changes {
        let length = value.len();
        match tag {
            ChangeTag::Equal => {
                flush(&mut deleted, &mut inserted);
                old_offset += length;
                new_offset += length;
            }
            ChangeTag::Delete => {
                extend(&mut deleted, old_offset..old_offset + length);
                old_offset += length;
            }
            ChangeTag::Insert => {
                extend(&mut inserted, new_offset..new_offset + length);
                new_offset += length;
            }
        }
    }
    flush(&mut deleted, &mut inserted);
    (old_ranges, new_ranges)
}

/// Share of visible (non-whitespace) text two lines have in common below
/// which they are a rewrite, not an edit, as delta's `max-line-distance`
/// (default 0.6). Emphasising a rewrite marks only the stray spaces and
/// punctuation the lines happen to share, which reads as noise.
const MIN_LINE_SIMILARITY: f32 = 0.4;

fn related(changes: &[(ChangeTag, &str)]) -> bool {
    let visible = |text: &str| text.chars().filter(|c| !c.is_whitespace()).count();
    let (mut shared, mut total) = (0, 0);
    for &(tag, value) in changes {
        let count = visible(value);
        match tag {
            // Counted once per side, so a fully shared line scores 1.
            ChangeTag::Equal => {
                shared += 2 * count;
                total += 2 * count;
            }
            ChangeTag::Delete | ChangeTag::Insert => total += count,
        }
    }
    // Lossy usize to f32 is fine: a ratio of line lengths.
    total == 0 || shared as f32 >= MIN_LINE_SIMILARITY * total as f32
}

/// Word runs, whitespace runs and single punctuation characters, so `true,`
/// still matches `true` (whitespace-only splitting keeps them one token).
fn tokens(text: &str) -> Vec<&str> {
    let class = |c: char| {
        if c.is_alphanumeric() || c == '_' {
            0
        } else if c.is_whitespace() {
            1
        } else {
            2
        }
    };
    let mut tokens = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        let joins = class(c) != 2
            && chars
                .peek()
                .is_some_and(|&(_, next)| class(next) == class(c));
        if !joins {
            tokens.push(&text[start..index + c.len_utf8()]);
            start = index + c.len_utf8();
        }
    }
    debug_assert_eq!(tokens.concat(), text);
    tokens
}

/// Places each pure insertion or deletion where its edges fall on token
/// boundaries, as git's indent heuristic does for line groups. Myers ties are
/// otherwise arbitrary: appending `, optional = true` after `= true` can come
/// out as `true, optional = `. Among equally good spots the rightmost wins.
fn slide_runs(changes: &mut [(ChangeTag, &str)]) {
    let mut start = 0;
    while start < changes.len() {
        let tag = changes[start].0;
        if tag == ChangeTag::Equal {
            start += 1;
            continue;
        }
        let mut end = start;
        while changes
            .get(end)
            .is_some_and(|change| change.0 != ChangeTag::Equal)
        {
            end += 1;
        }
        if changes[start..end].iter().all(|change| change.0 == tag) {
            // Same text at both ends, so swapping two tags moves the run one token.
            while start > 0 && changes[start - 1] == (ChangeTag::Equal, changes[end - 1].1) {
                (changes[start - 1].0, changes[end - 1].0) = (tag, ChangeTag::Equal);
                (start, end) = (start - 1, end - 1);
            }
            let mut best = (boundary_score(changes, start, end), start);
            while changes.get(end) == Some(&(ChangeTag::Equal, changes[start].1)) {
                (changes[start].0, changes[end].0) = (ChangeTag::Equal, tag);
                (start, end) = (start + 1, end + 1);
                best = best.max((boundary_score(changes, start, end), start));
            }
            while start > best.1 {
                (changes[start - 1].0, changes[end - 1].0) = (tag, ChangeTag::Equal);
                (start, end) = (start - 1, end - 1);
            }
        }
        start = end;
    }
}

/// One point per edge of `changes[start..end]` that sits on a separator.
fn boundary_score(changes: &[(ChangeTag, &str)], start: usize, end: usize) -> u8 {
    let class = |token: Option<&str>, opening: bool| match token.and_then(|t| t.chars().next()) {
        None => true,
        Some(c) => {
            c.is_whitespace()
                || ",;".contains(c)
                || (if opening { "([{" } else { ")]}" }).contains(c)
        }
    };
    let before = start.checked_sub(1).map(|index| changes[index].1);
    let starts = class(before, true) || changes[start].1.starts_with([',', ';']);
    let after = changes.get(end).map(|change| change.1);
    let ends = class(after, false) || class(Some(changes[end - 1].1), false);
    u8::from(starts) + u8::from(ends)
}

fn extend(run: &mut Option<Range<usize>>, range: Range<usize>) {
    match run {
        Some(run) => run.end = range.end,
        None => *run = Some(range),
    }
}

/// A replaced word still shares most of its characters with its replacement
/// (`"2.1.101"` -> `"2.1.100"`), so shrink both ranges to the differing middle.
fn trim_common_ends(
    old: &str,
    new: &str,
    old_range: Range<usize>,
    new_range: Range<usize>,
) -> (Option<Range<usize>>, Option<Range<usize>>) {
    let prefix = old
        .char_indices()
        .zip(new.chars())
        .find(|((_, a), b)| a != b)
        .map_or(old.len().min(new.len()), |((index, _), _)| index);
    let suffix = old[prefix..]
        .char_indices()
        .rev()
        .zip(new[prefix..].chars().rev())
        .take_while(|((_, a), b)| a == b)
        .last()
        .map_or(0, |((index, _), _)| old.len() - prefix - index);
    let keep = |range: Range<usize>, length: usize| {
        let range = range.start + prefix..range.end - suffix;
        (range.end > range.start || length == 0).then_some(range)
    };
    (keep(old_range, old.len()), keep(new_range, new.len()))
}

fn push_range(ranges: &mut Vec<Range<usize>>, range: Range<usize>) {
    if let Some(last) = ranges.last_mut()
        && last.end == range.start
    {
        last.end = range.end;
    } else {
        ranges.push(range);
    }
}

fn configured_highlighter(extension: Option<&str>) -> Option<HighlightConfiguration> {
    let mut config = config_for(extension)?;
    config.configure(HIGHLIGHT_NAMES);
    Some(config)
}

fn config_for(extension: Option<&str>) -> Option<HighlightConfiguration> {
    let (language, highlights, injections, locals) = match extension? {
        "rs" => (
            tree_sitter_rust::LANGUAGE,
            tree_sitter_rust::HIGHLIGHTS_QUERY,
            tree_sitter_rust::INJECTIONS_QUERY,
            "",
        ),
        "js" | "jsx" | "mjs" | "cjs" => (
            tree_sitter_javascript::LANGUAGE,
            tree_sitter_javascript::HIGHLIGHT_QUERY,
            tree_sitter_javascript::INJECTIONS_QUERY,
            tree_sitter_javascript::LOCALS_QUERY,
        ),
        "json" | "jsonc" => (
            tree_sitter_javascript::LANGUAGE,
            tree_sitter_javascript::HIGHLIGHT_QUERY,
            tree_sitter_javascript::INJECTIONS_QUERY,
            tree_sitter_javascript::LOCALS_QUERY,
        ),
        "lean" => {
            return HighlightConfiguration::new(
                tree_sitter_lean4::language(),
                "lean",
                LEAN_HIGHLIGHTS_QUERY,
                "",
                "",
            )
            .ok();
        }
        "md" | "markdown" => (
            tree_sitter_md_025::LANGUAGE,
            tree_sitter_md_025::HIGHLIGHT_QUERY_BLOCK,
            tree_sitter_md_025::INJECTION_QUERY_BLOCK,
            "",
        ),
        "ts" => (
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
            tree_sitter_typescript::HIGHLIGHTS_QUERY,
            "",
            tree_sitter_typescript::LOCALS_QUERY,
        ),
        "tsx" => (
            tree_sitter_typescript::LANGUAGE_TSX,
            tree_sitter_typescript::HIGHLIGHTS_QUERY,
            "",
            tree_sitter_typescript::LOCALS_QUERY,
        ),
        // Cargo.lock is TOML even though its conventional extension is `.lock`.
        "toml" | "lock" => (
            tree_sitter_toml_ng::LANGUAGE,
            tree_sitter_toml_ng::HIGHLIGHTS_QUERY,
            "",
            "",
        ),
        _ => return None,
    };
    HighlightConfiguration::new(
        language.into(),
        extension.unwrap_or("source"),
        highlights,
        injections,
        locals,
    )
    .ok()
}

/// One palette for every row, so a token looks the same whether it was
/// added, removed or left alone: the row background alone says which. The
/// colours are pale so they stay legible on the red and green backgrounds.
fn syntax_style(name: &str) -> Style {
    match name {
        "comment" => Style::default()
            .fg(REVIEW_COMMENT)
            .add_modifier(Modifier::ITALIC),
        "string" | "string.escape" => Style::default().fg(REVIEW_TYPE),
        "keyword" | "operator" => Style::default()
            .fg(REVIEW_KEYWORD)
            .add_modifier(Modifier::BOLD),
        "function" | "function.builtin" => Style::default().fg(REVIEW_FUNCTION),
        "type" | "type.builtin" | "constructor" => Style::default().fg(REVIEW_TYPE),
        "number" | "constant" | "constant.builtin" => Style::default().fg(REVIEW_CONSTANT),
        "attribute" | "tag" => Style::default().fg(REVIEW_KEYWORD),
        "text.title" => Style::default()
            .fg(REVIEW_FUNCTION)
            .add_modifier(Modifier::BOLD),
        "text.literal" => Style::default().fg(REVIEW_TYPE),
        "text.emphasis" | "text.strong" => Style::default().fg(BODY).add_modifier(Modifier::ITALIC),
        "text.uri" | "text.reference" => Style::default().fg(REVIEW_FUNCTION),
        _ => Style::default().fg(BODY),
    }
}

fn merge_background(mut foreground: Style, background: Style) -> Style {
    foreground.bg = background.bg;
    foreground
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_rows_show_gits_status_letter_like_tig() {
        let change = |kind, status| crate::git::Change {
            path: "src/lib.rs".into(),
            kind,
            status,
        };
        assert_eq!(
            tree_marker(&change(crate::git::ChangeKind::Staged, 'A')),
            "A "
        );
        assert_eq!(
            tree_marker(&change(crate::git::ChangeKind::Staged, 'M')),
            "M "
        );
        assert_eq!(
            tree_marker(&change(crate::git::ChangeKind::Unstaged, 'D')),
            "D "
        );
        assert_eq!(
            tree_marker(&change(crate::git::ChangeKind::Untracked, '?')),
            "? "
        );
    }

    #[test]
    fn file_rows_colour_the_status_letter_and_dim_the_directory() {
        let change = |path: &str, status| crate::git::Change {
            path: path.into(),
            kind: crate::git::ChangeKind::Staged,
            status,
        };
        let parts = |spans: Vec<Span<'static>>| {
            spans
                .into_iter()
                .map(|span| (span.content.into_owned(), span.style.fg))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            parts(file_row(&change("src/lib.rs", 'A'))),
            [
                ("A ".to_owned(), Some(LIVE_GREEN)),
                ("src/".to_owned(), Some(MUTED)),
                ("lib.rs".to_owned(), Some(BODY)),
            ]
        );
        assert_eq!(
            parts(file_row(&change("Cargo.toml", 'M'))),
            [
                ("M ".to_owned(), Some(AMBER)),
                ("Cargo.toml".to_owned(), Some(BODY)),
            ]
        );
        assert_eq!(file_row(&change("gone.rs", 'D'))[0].style.fg, Some(CRIMSON));
        assert_eq!(
            file_row(&change("moved.rs", 'R'))[0].style.fg,
            Some(STRUCTURAL)
        );
        assert_eq!(file_row(&change("new.txt", '?'))[0].style.fg, Some(MUTED));
    }

    #[test]
    fn changed_lines_keep_the_context_gutter_so_columns_line_up() {
        let rendered = highlighted_diff("+fn main() {}\n-old\n same", Some("rs"));
        assert_eq!(rendered[0].spans[0].content, " ");
        assert_eq!(rendered[1].spans[0].content, " ");
        assert_eq!(rendered[2].spans[0].content, " ");
    }

    #[test]
    fn paired_changes_have_line_and_intraline_backgrounds() {
        let rendered = highlighted_diff("@@ -1 +1 @@\n-old value\n+new value", None);
        let removed = &rendered[1];
        let added = &rendered[2];
        assert_eq!(removed.spans[0].style.bg, Some(REMOVED_BACKGROUND));
        assert_eq!(added.spans[0].style.bg, Some(ADDED_BACKGROUND));
        assert!(
            removed
                .spans
                .iter()
                .any(|span| span.style.bg == Some(REMOVED_CHANGE_BACKGROUND))
        );
        assert!(
            added
                .spans
                .iter()
                .any(|span| span.style.bg == Some(ADDED_CHANGE_BACKGROUND))
        );
    }

    #[test]
    fn replaced_words_highlight_only_their_differing_characters() {
        let (old, new) = intraline_change_ranges("version = \"2.1.101\"", "version = \"2.1.100\"");
        assert_eq!(old, vec![17..18]);
        assert_eq!(new, vec![17..18]);
        // "bar)" -> "bazaar)" is a pure insertion of "zaa" after "ba".
        let (old, new) = intraline_change_ranges("foo(a, bar)", "foo(a, bazaar)");
        assert_eq!(old, Vec::<Range<usize>>::new());
        assert_eq!(new, vec![9..12]);
    }

    #[test]
    fn unrelated_lines_get_no_word_highlights() {
        // Only `let`, `=`, `();` and the spaces are shared: emphasising the
        // rest would claim the punctuation survived a rewrite.
        let (old, new) = intraline_change_ranges(
            "    let at = default_layout();",
            "    let mut bad_k = raw.clone();",
        );
        assert_eq!(old, Vec::<Range<usize>>::new());
        assert_eq!(new, Vec::<Range<usize>>::new());
        // A rename keeps most of the line, so it still highlights.
        let (old, new) = intraline_change_ranges("let x = compute(a);", "let y = compute(a);");
        assert_eq!(old, vec![4..5]);
        assert_eq!(new, vec![4..5]);
    }

    #[test]
    fn inserted_words_slide_to_end_after_the_repeated_token() {
        // Myers may match either `true`; the edit a reader made appends after the first.
        let old = "reqwest = { workspace = true }";
        let new = "reqwest = { workspace = true, optional = true }";
        let (old_ranges, new_ranges) = intraline_change_ranges(old, new);
        assert_eq!(old_ranges, Vec::<Range<usize>>::new());
        assert_eq!(new_ranges, vec![28..45]);
        assert_eq!(&new[28..45], ", optional = true");
        let (old_ranges, new_ranges) = intraline_change_ranges(new, old);
        assert_eq!(old_ranges, vec![28..45]);
        assert_eq!(new_ranges, Vec::<Range<usize>>::new());
    }

    #[test]
    fn intraline_insertions_use_the_displayed_diff_body_offsets() {
        let old = "            [\"rm\", \"--cached\", \"--ignore-unmatch\", \"--\", &path],";
        let new =
            "            [\"rm\", \"--cached\", \"--force\", \"--ignore-unmatch\", \"--\", &path],";
        let rendered = highlighted_diff(&format!("-{old}\n+{new}"), Some("rs"));
        let inserted = rendered[1]
            .spans
            .iter()
            .filter(|span| span.style.bg == Some(ADDED_CHANGE_BACKGROUND))
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert_eq!(inserted, "\"--force\", ");
    }

    #[test]
    fn a_merged_deletion_shows_only_the_removed_bit_struck_through() {
        use crate::layout::{SplitMode, diff_rows};
        let diff = "@@ -1 +1 @@\n-f = [\"proving\", \"test-utilities\"]\n+f = [\"proving\"]";
        let rows = diff_rows(diff, 80, SplitMode::Auto);
        let composed = compose_rows(&rows, &highlighted_diff(diff, Some("toml")), 80);
        assert_eq!(composed.len(), 2);
        let merged = &composed[1];
        assert!(
            merged
                .spans
                .iter()
                .all(|span| span.style.bg != Some(REMOVED_BACKGROUND)),
            "no whole-line wash: {merged:?}"
        );
        let struck: String = merged
            .spans
            .iter()
            .filter(|span| span.style.add_modifier.contains(Modifier::CROSSED_OUT))
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(struck, ", \"test-utilities\"");
    }

    #[test]
    fn split_rows_compose_both_highlighted_sides_around_a_divider() {
        use crate::layout::{SplitMode, diff_rows, display_text};
        let diff = "@@ -1,2 +1,2 @@\n ctx\n-let old = 1;\n+let new = 1;\n+extra();";
        let rows = diff_rows(diff, 41, SplitMode::Auto);
        let lines = compose_rows(&rows, &highlighted_diff(diff, Some("rs")), 41);
        let text = |line: &Line| {
            line.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        };
        let display = display_text(diff, &rows, 41);
        // Same columns as the text the cursor and mouse count in; only the
        // +/- sign is drawn as a blank gutter.
        for (line, shown) in lines.iter().zip(display.lines()) {
            let blanked: String = shown.replace("│-", "│ ").replace("│+", "│ ");
            let blanked = blanked
                .strip_prefix(['-', '+'])
                .map_or(blanked.clone(), |rest| format!(" {rest}"));
            assert_eq!(text(line), blanked);
        }
        let split = &lines[2];
        let divider = split.spans.iter().find(|s| s.content == "│").unwrap();
        assert_eq!(divider.style.fg, Some(MUTED));
        let right_of_divider = split
            .spans
            .iter()
            .skip_while(|s| s.content != "│")
            .any(|s| s.style.bg == Some(ADDED_CHANGE_BACKGROUND));
        assert!(
            right_of_divider,
            "intraline highlight survives on the new side"
        );
    }

    #[test]
    fn a_token_keeps_one_colour_whether_added_removed_or_unchanged() {
        let rendered = highlighted_diff(" use a;\n-use b;\n+use c;", Some("rs"));
        let keyword_fg = |line: &Line| {
            line.spans
                .iter()
                .find(|span| span.content.as_ref() == "use")
                .and_then(|span| span.style.fg)
        };
        let colours: Vec<_> = rendered.iter().map(keyword_fg).collect();
        assert!(colours[0].is_some(), "{rendered:?}");
        assert_eq!(colours, [colours[0]; 3]);
    }

    #[test]
    fn syntax_uses_high_contrast_colours_on_changed_rows() {
        let rendered = highlighted_diff("-const OLD: u32 = 1;\n+fn replacement() {}", Some("rs"));
        assert!(
            rendered[0]
                .spans
                .iter()
                .any(|span| span.style.fg == Some(REVIEW_KEYWORD))
        );
        assert!(
            rendered[1]
                .spans
                .iter()
                .any(|span| span.style.fg == Some(REVIEW_FUNCTION))
        );
    }

    #[test]
    fn only_content_change_lines_paint_the_full_row_background() {
        assert_eq!(diff_line_background("+added"), Some(ADDED_BACKGROUND));
        assert_eq!(diff_line_background("-removed"), Some(REMOVED_BACKGROUND));
        assert_eq!(diff_line_background("+++ b/file.rs"), None);
        assert_eq!(diff_line_background("--- a/file.rs"), None);
        assert_eq!(diff_line_background(" unchanged"), None);
    }

    #[test]
    fn selection_span_maps_text_positions_to_visual_rows_and_columns() {
        assert_eq!(
            selection_span("alpha\nbeta", false, 20, (0, 1), (1, 2)),
            (0, 1, 1, 2)
        );
        // Width 3 wraps "alphabet" as alp|hab|et: byte 4 is row 1 col 1 and
        // the second line starts on row 3.
        assert_eq!(
            selection_span("alphabet\nx", true, 3, (0, 4), (1, 1)),
            (1, 1, 3, 1)
        );
    }

    #[test]
    fn wrapping_accounts_for_each_visible_terminal_row() {
        assert_eq!(visual_rows_for_width(9, true, 4), 3);
        assert_eq!(visual_rows_for_width(9, false, 4), 1);
    }

    #[test]
    fn unsupported_extensions_still_render() {
        let rendered = highlighted_diff(" plain", Some("unknown"));
        assert_eq!(rendered.len(), 1);
    }

    #[test]
    fn lean_uses_its_tree_sitter_grammar() {
        let rendered = highlighted_diff("+theorem answer : 1 = 1 := by rfl", Some("lean"));
        assert!(rendered[0].spans.len() > 1);
    }

    #[test]
    fn markdown_uses_its_tree_sitter_grammar() {
        let rendered = highlighted_diff("+# Heading\n+`let x = 1`", Some("md"));
        assert!(rendered[0].spans.len() > 1);
    }

    #[test]
    fn markdown_prose_is_neutral_while_headings_remain_accented() {
        let rendered = highlighted_diff("+Plain prose\n+# Heading", Some("md"));
        let prose = rendered[0]
            .spans
            .iter()
            .find(|span| span.content == "Plain prose")
            .expect("prose span");
        assert_eq!(prose.style.fg, Some(BODY));
        assert!(
            rendered[1]
                .spans
                .iter()
                .any(|span| span.style.fg == Some(REVIEW_FUNCTION))
        );
    }

    #[test]
    fn markdown_shell_fences_highlight_shell_commands() {
        let rendered = highlighted_file("```sh\necho \"$HOME\"\n```", Some("md"));
        assert!(
            rendered[1]
                .spans
                .iter()
                .any(|span| span.style.fg == Some(REVIEW_FUNCTION))
        );
    }

    #[test]
    fn json_uses_its_tree_sitter_grammar() {
        let rendered = highlighted_diff("+{\"enabled\": true, \"count\": 1}", Some("json"));
        assert!(rendered[0].spans.len() > 1);
    }

    #[test]
    fn cargo_lock_uses_the_toml_grammar() {
        let rendered = highlighted_file("version = 4", Some("lock"));
        assert!(rendered[0].spans.len() > 1);
    }

    fn branch_commit(
        subject: &str,
        added: usize,
        removed: usize,
        pushed: bool,
    ) -> crate::git::BranchCommit {
        crate::git::BranchCommit {
            commit: crate::git::Commit {
                revision: "0".repeat(40),
                subject: subject.to_owned(),
            },
            added,
            removed,
            pushed,
        }
    }

    fn line_text(line: &Line) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn the_selected_file_stays_marked_when_the_diff_has_focus() {
        let (focused, resting) = (selection_style(true), selection_style(false));
        assert_eq!(focused.bg, Some(STRUCTURAL));
        assert_eq!(resting.bg, Some(RESTING_SELECTION));
        assert_ne!(resting.bg, focused.bg);
    }

    #[test]
    fn an_unpushed_commit_row_wears_a_green_plus_and_a_pushed_one_does_not() {
        let unpushed = commit_row(&branch_commit("fix: tidy", 12, 2, false), 12, false, 50);
        let text = line_text(&unpushed);
        assert!(text.starts_with('+'), "{text:?}");
        let subject = unpushed
            .spans
            .iter()
            .find(|s| s.content.contains("fix: tidy"))
            .unwrap();
        assert_eq!(subject.style.fg, Some(LIVE_GREEN));

        let pushed = commit_row(&branch_commit("feat: rail", 210, 31, true), 241, false, 50);
        let text = line_text(&pushed);
        assert!(text.starts_with(' '), "{text:?}");
        let subject = pushed
            .spans
            .iter()
            .find(|s| s.content.contains("feat: rail"))
            .unwrap();
        assert_eq!(subject.style.fg, Some(BODY));
    }

    #[test]
    fn a_commit_row_shows_its_fold_size_and_bar_in_exactly_its_width() {
        let small = line_text(&commit_row(
            &branch_commit("small", 4, 4, false),
            241,
            false,
            40,
        ));
        let big = line_text(&commit_row(
            &branch_commit("big", 210, 31, true),
            241,
            true,
            40,
        ));
        assert!(
            small.contains('▸') && big.contains('▾'),
            "{small:?} {big:?}"
        );
        assert!(small.contains("+4") && small.contains("−4"), "{small:?}");
        assert!(big.contains("+210") && big.contains("−31"), "{big:?}");
        assert!(big.trim_end().ends_with('█'), "{big:?}");
        assert!(!small.trim_end().ends_with('█'), "{small:?}");
        assert_eq!(small.width(), 40, "{small:?}");
        assert_eq!(big.width(), 40, "{big:?}");
        let long = "docs: a subject far too long to fit in the narrow file pane";
        let cut = line_text(&commit_row(&branch_commit(long, 1, 0, false), 1, false, 30));
        assert_eq!(cut.width(), 30, "{cut:?}");
        assert!(cut.contains('…'), "{cut:?}");
    }
}
