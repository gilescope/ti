use crate::app::{App, Pane, TreeItem, hunk_line_numbers};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Paragraph},
};
use tree_sitter_highlight::{Highlight, HighlightConfiguration, HighlightEvent, Highlighter};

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

pub fn draw(frame: &mut Frame, app: &App) {
    let area = frame.area();
    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(31), Constraint::Percentage(69)])
        .split(area);
    draw_tree(frame, app, columns[0]);
    draw_diff(frame, app, columns[1]);
}

fn draw_tree(frame: &mut Frame, app: &App, area: Rect) {
    let viewport_height = usize::from(area.height.saturating_sub(2)).max(1);
    let first_visible = app
        .selected
        .saturating_sub(viewport_height.saturating_sub(1));
    let lines = app
        .items
        .iter()
        .enumerate()
        .skip(first_visible)
        .take(viewport_height)
        .map(|(index, item)| {
            let selected = index == app.selected && app.focused_pane == Pane::Tree;
            let prefix = "  ".repeat(item.depth());
            let (marker, colour) = match item {
                TreeItem::Group { expanded, .. } | TreeItem::Folder { expanded, .. } => {
                    (if *expanded { "▾ " } else { "▸ " }, STRUCTURAL)
                }
                TreeItem::File { change, .. } => (
                    match change.kind {
                        crate::git::ChangeKind::Staged => "+ ",
                        crate::git::ChangeKind::Unstaged => "~ ",
                        crate::git::ChangeKind::Untracked => "? ",
                        crate::git::ChangeKind::LastCommit => "• ",
                    },
                    change_colour(item),
                ),
            };
            let style = if selected {
                Style::default()
                    .fg(NEAR_BLACK)
                    .bg(STRUCTURAL)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(colour)
            };
            Line::from(Span::styled(
                format!("{prefix}{marker}{}", item.label()),
                style,
            ))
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
                .title_bottom(Line::from(" Enter expand/collapse · → diff ").right_aligned())
                .border_style(border_style),
        ),
        area,
    );
}

fn change_colour(item: &TreeItem) -> Color {
    match item {
        TreeItem::File { change, .. } => match change.kind {
            crate::git::ChangeKind::Staged => LIVE_GREEN,
            crate::git::ChangeKind::Unstaged => AMBER,
            crate::git::ChangeKind::Untracked => AMBER,
            crate::git::ChangeKind::LastCommit => STRUCTURAL,
        },
        _ => STRUCTURAL,
    }
}

fn draw_diff(frame: &mut Frame, app: &App, area: Rect) {
    let title = match app.selected_change() {
        Some(change) => {
            let hunk_count = hunk_line_numbers(&app.diff).len();
            let hunk = if hunk_count > 0 {
                format!(" · hunk {}/{}", app.selected_hunk + 1, hunk_count)
            } else {
                String::new()
            };
            let mode = if app.file_view {
                "FILE"
            } else {
                change.kind.label()
            };
            format!(" {} · {}{} ", mode, change.path.display(), hunk)
        }
        None => " Diff ".to_owned(),
    };
    let lines = if app.preview_pending() {
        vec![Line::from(Span::styled(
            " waiting for selection to settle… ",
            Style::default().fg(MUTED),
        ))]
    } else if app.file_view {
        app.rendered_file.clone()
    } else {
        app.rendered_diff.clone()
    };
    let border_style = if app.focused_pane == Pane::Diff {
        Style::default().fg(STRUCTURAL)
    } else {
        Style::default()
    };
    let paragraph = Paragraph::new(Text::from(lines))
        .scroll((app.diff_scroll, 0))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(title)
                .title_bottom(
                    Line::from(
                        " q quit · ← tree · ↑↓ scroll · j/k hunks · v file/diff · u toggle stage ",
                    )
                    .right_aligned(),
                )
                .border_style(border_style),
        );
    frame.render_widget(paragraph, area);
}

pub fn highlighted_diff(diff: &str, extension: Option<&str>) -> Vec<Line<'static>> {
    let config = configured_highlighter(extension);
    let mut highlighter = Highlighter::new();
    diff.lines()
        .map(|line| highlight_diff_line(line, config.as_ref(), &mut highlighter))
        .collect()
}

pub fn highlighted_file(file: &str, extension: Option<&str>) -> Vec<Line<'static>> {
    let config = configured_highlighter(extension);
    let mut highlighter = Highlighter::new();
    file.lines()
        .map(|line| {
            Line::from(highlight_source(
                line,
                config.as_ref(),
                &mut highlighter,
                Style::default().fg(BODY),
            ))
        })
        .collect()
}

fn highlight_diff_line(
    line: &str,
    config: Option<&HighlightConfiguration>,
    highlighter: &mut Highlighter,
) -> Line<'static> {
    let (prefix, body, base) = if line.starts_with("+++") || line.starts_with("---") {
        (
            "",
            line,
            Style::default().fg(STRUCTURAL).add_modifier(Modifier::BOLD),
        )
    } else if let Some(body) = line.strip_prefix('+') {
        (
            "+",
            body,
            Style::default().fg(LIVE_GREEN).add_modifier(Modifier::BOLD),
        )
    } else if let Some(body) = line.strip_prefix('-') {
        (
            "-",
            body,
            Style::default().fg(CRIMSON).add_modifier(Modifier::BOLD),
        )
    } else if line.starts_with("@@") {
        (
            "",
            line,
            Style::default().fg(STRUCTURAL).add_modifier(Modifier::BOLD),
        )
    } else if line.starts_with("diff ") || line.starts_with("index ") {
        ("", line, Style::default().fg(MUTED))
    } else {
        (
            " ",
            line.strip_prefix(' ').unwrap_or(line),
            Style::default().fg(BODY),
        )
    };
    let mut spans = vec![Span::styled(prefix.to_owned(), base)];
    spans.extend(highlight_source(body, config, highlighter, base));
    Line::from(spans)
}

fn highlight_source(
    source: &str,
    config: Option<&HighlightConfiguration>,
    highlighter: &mut Highlighter,
    fallback: Style,
) -> Vec<Span<'static>> {
    let Some(config) = config else {
        return vec![Span::styled(source.to_owned(), fallback)];
    };
    let Ok(events) = highlighter.highlight(config, source.as_bytes(), None, |_| None) else {
        return vec![Span::styled(source.to_owned(), fallback)];
    };
    let mut current = fallback;
    let mut spans = Vec::new();
    for event in events.flatten() {
        match event {
            HighlightEvent::HighlightStart(Highlight(index)) => {
                current = syntax_style(HIGHLIGHT_NAMES[index])
            }
            HighlightEvent::HighlightEnd => current = fallback,
            HighlightEvent::Source { start, end } => spans.push(Span::styled(
                source[start..end].to_owned(),
                merge_background(current, fallback),
            )),
        }
    }
    if spans.is_empty() {
        spans.push(Span::styled(source.to_owned(), fallback));
    }
    spans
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
        "toml" => (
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

fn syntax_style(name: &str) -> Style {
    match name {
        "comment" => Style::default().fg(MUTED).add_modifier(Modifier::ITALIC),
        "string" | "string.escape" => Style::default().fg(AMBER),
        "keyword" | "operator" => Style::default().fg(CRIMSON).add_modifier(Modifier::BOLD),
        "function" | "function.builtin" => Style::default().fg(STRUCTURAL),
        "type" | "type.builtin" | "constructor" => Style::default().fg(AMBER),
        "number" | "constant" | "constant.builtin" => Style::default().fg(LIVE_GREEN),
        "attribute" | "tag" => Style::default().fg(AMBER),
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
    fn diff_lines_keep_their_change_prefix() {
        let rendered = highlighted_diff("+fn main() {}\n-old", Some("rs"));
        assert_eq!(rendered[0].spans[0].content, "+");
        assert_eq!(rendered[1].spans[0].content, "-");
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
    fn json_uses_its_tree_sitter_grammar() {
        let rendered = highlighted_diff("+{\"enabled\": true, \"count\": 1}", Some("json"));
        assert!(rendered[0].spans.len() > 1);
    }
}
