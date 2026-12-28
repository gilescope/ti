use crate::layout::{self, Row, SplitMode, half_widths};
use crate::{
    diff::expand_tabs,
    git::{BranchHistory, Change, ChangeGroup, ChangeKind, Commit, Repository},
    render,
};
use anyhow::{Context, Result};
use ratatui::text::Line;
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Narrowest the file pane goes: room for the title and the key footer.
pub const MIN_TREE_WIDTH: u16 = 20;

const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(125);

#[derive(Debug, Clone)]
pub enum TreeItem {
    Group {
        label: String,
        expanded: bool,
    },
    /// A branch commit, `HEAD~offset`, listed after the worktree groups.
    Commit {
        offset: usize,
        expanded: bool,
    },
    /// `commit` is the `HEAD~offset` of the commit row it sits under.
    File {
        change: Change,
        commit: Option<usize>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Tree,
    Diff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct CopyPoint {
    line: usize,
    byte: usize,
}

impl TreeItem {
    pub fn label(&self) -> &str {
        match self {
            Self::Group { label, .. } => label,
            Self::Commit { .. } => "",
            Self::File { change, .. } => change.path.to_str().unwrap_or("<non-UTF-8 path>"),
        }
    }

    pub fn depth(&self) -> usize {
        match self {
            Self::Group { .. } | Self::Commit { .. } => 0,
            Self::File { .. } => 1,
        }
    }

    pub fn change(&self) -> Option<&Change> {
        match self {
            Self::File { change, .. } => Some(change),
            Self::Group { .. } | Self::Commit { .. } => None,
        }
    }
}

#[derive(Debug)]
pub struct App {
    pub repository: Repository,
    groups: Vec<ChangeGroup>,
    commit_offset: usize,
    pub selected_commit: Option<Commit>,
    branch_history: Option<BranchHistory>,
    /// Revisions of the commit rows shown unfolded.
    expanded_commits: std::collections::BTreeSet<String>,
    /// Each unfolded commit's files, read once per revision.
    commit_files: std::collections::BTreeMap<String, Vec<Change>>,
    pub items: Vec<TreeItem>,
    pub selected: usize,
    /// The selected change's patch as Git produced it: the source of hunks for `git apply`.
    pub(crate) patch: String,
    /// `patch` and the file contents with tabs expanded for display and copying.
    pub diff: String,
    pub file: String,
    /// Syntax-highlighted lines are prepared only when the selected file changes,
    /// never as part of the terminal's redraw loop.
    pub rendered_diff: Vec<Line<'static>>,
    pub rendered_file: Vec<Line<'static>>,
    /// Which diff lines share a display row (see `layout`), for the pane
    /// width last drawn. `layout_text` is the text of those rows, and is
    /// `None` when nothing is split so rows are just the lines of `diff`.
    pub split_mode: SplitMode,
    pub diff_rows: Vec<Row>,
    layout_text: Option<String>,
    layout_width: usize,
    pub file_view: bool,
    /// The right pane holds a commit message, not a patch.
    pub message_view: bool,
    pub wrap_lines: bool,
    pub context_lines: usize,
    preview_due: Option<Instant>,
    pub diff_scroll: u16,
    pub diff_cursor: u16,
    max_diff_scroll: u16,
    diff_viewport_rows: u16,
    pub selected_hunk: usize,
    pub focused_pane: Pane,
    pub should_quit: bool,
    pub tree_width_percent: u16,
    expanded: std::collections::BTreeSet<String>,
    copy_anchor: Option<CopyPoint>,
    copy_cursor: Option<CopyPoint>,
    resizing_split: bool,
}

impl App {
    pub fn open(path: Option<PathBuf>) -> Result<Self> {
        let repository = Repository::open(path.unwrap_or_else(|| PathBuf::from(".")))?;
        let groups = repository.changes()?;
        let selected_commit = groups
            .iter()
            .any(|group| group.kind == ChangeKind::LastCommit)
            .then(|| repository.commit_at(0))
            .transpose()?
            .flatten();
        let branch_history = repository.branch_history();
        let mut app = Self {
            repository,
            groups,
            commit_offset: 0,
            selected_commit,
            branch_history,
            expanded_commits: std::collections::BTreeSet::new(),
            commit_files: std::collections::BTreeMap::new(),
            items: Vec::new(),
            selected: 0,
            patch: String::new(),
            diff: String::new(),
            file: String::new(),
            rendered_diff: Vec::new(),
            rendered_file: Vec::new(),
            split_mode: SplitMode::Auto,
            diff_rows: Vec::new(),
            layout_text: None,
            layout_width: 0,
            file_view: false,
            message_view: false,
            wrap_lines: false,
            context_lines: 3,
            preview_due: None,
            diff_scroll: 0,
            diff_cursor: 0,
            max_diff_scroll: 0,
            diff_viewport_rows: 1,
            selected_hunk: 0,
            focused_pane: Pane::Tree,
            should_quit: false,
            tree_width_percent: 31,
            expanded: std::collections::BTreeSet::new(),
            copy_anchor: None,
            copy_cursor: None,
            resizing_split: false,
        };
        if !app.branch_commits().is_empty() {
            app.selected_commit = None;
        }
        app.rebuild_tree();
        app.refresh_diff()?;
        Ok(app)
    }

    pub fn refresh(&mut self) -> Result<()> {
        self.groups = self.repository.changes()?;
        self.commit_offset = 0;
        self.branch_history = self.repository.branch_history();
        self.selected_commit = self
            .groups
            .iter()
            .any(|group| group.kind == ChangeKind::LastCommit)
            .then(|| self.repository.commit_at(0))
            .transpose()?
            .flatten();
        if !self.branch_commits().is_empty() {
            self.selected_commit = None;
        }
        self.rebuild_tree();
        self.selected = self.selected.min(self.items.len().saturating_sub(1));
        self.diff_scroll = 0;
        self.diff_cursor = 0;
        self.selected_hunk = 0;
        self.preview_due = None;
        self.refresh_diff()
    }

    pub fn select_next(&mut self) -> Result<()> {
        if !self.items.is_empty() {
            self.selected = (self.selected + 1).min(self.items.len() - 1);
        }
        self.schedule_preview();
        Ok(())
    }

    /// The first item shown in a file list `viewport_height` rows tall: it
    /// scrolls just enough to keep the selection on screen.
    pub fn tree_first_visible(&self, viewport_height: usize) -> usize {
        self.selected
            .saturating_sub(viewport_height.max(1).saturating_sub(1))
    }

    /// Selects the item drawn on `row` of the file list's content; a row past
    /// the last item changes nothing.
    pub fn click_tree_row(&mut self, row: usize, viewport_height: usize) -> Result<()> {
        if row >= viewport_height {
            return Ok(());
        }
        let index = self.tree_first_visible(viewport_height) + row;
        if index < self.items.len() && index != self.selected {
            self.selected = index;
            self.schedule_preview();
        }
        Ok(())
    }

    pub fn select_previous(&mut self) -> Result<()> {
        self.selected = self.selected.saturating_sub(1);
        self.schedule_preview();
        Ok(())
    }

    pub fn toggle_selected(&mut self) -> Result<()> {
        let mut tree_changed = false;
        if let Some(item) = self.items.get(self.selected) {
            match item {
                TreeItem::Group { label, .. } => {
                    let key = label.clone();
                    if self.expanded.contains(&key) {
                        self.expanded.remove(&key);
                    } else {
                        self.expanded.insert(key);
                    }
                    self.rebuild_tree();
                    tree_changed = true;
                }
                &TreeItem::Commit { offset, .. } => {
                    self.toggle_commit(offset)?;
                    tree_changed = true;
                }
                TreeItem::File { .. } => {}
            }
        }
        if tree_changed {
            Ok(())
        } else {
            self.refresh_diff()
        }
    }

    pub fn collapse_selected(&mut self) -> Result<()> {
        let mut tree_changed = false;
        if let Some(item) = self.items.get(self.selected) {
            match item {
                TreeItem::Group { label, .. } => {
                    self.expanded.insert(label.clone());
                    self.rebuild_tree();
                    tree_changed = true;
                }
                &TreeItem::Commit {
                    offset,
                    expanded: true,
                } => {
                    self.toggle_commit(offset)?;
                    tree_changed = true;
                }
                TreeItem::Commit { .. } | TreeItem::File { .. } => {}
            }
        }
        if tree_changed {
            Ok(())
        } else {
            self.refresh_diff()
        }
    }

    /// Fold or unfold the commit row `HEAD~offset`, reading its files the
    /// first time it opens.
    fn toggle_commit(&mut self, offset: usize) -> Result<()> {
        let Some(commit) = self.branch_commits().get(offset).map(|c| c.commit.clone()) else {
            return Ok(());
        };
        if !self.expanded_commits.remove(&commit.revision) {
            if !self.commit_files.contains_key(&commit.revision) {
                let files = self
                    .repository
                    .changes_for_commit(&commit)?
                    .into_iter()
                    .flat_map(|group| group.changes)
                    .collect();
                self.commit_files.insert(commit.revision.clone(), files);
            }
            self.expanded_commits.insert(commit.revision);
        }
        self.rebuild_tree();
        Ok(())
    }

    pub fn branch_commits(&self) -> &[crate::git::BranchCommit] {
        self.branch_history
            .as_ref()
            .map_or(&[], |history| &history.commits)
    }

    pub fn focus_diff(&mut self) {
        self.focused_pane = Pane::Diff;
    }

    pub fn focus_tree(&mut self) {
        self.focused_pane = Pane::Tree;
    }

    pub fn previous_commit(&mut self) -> Result<()> {
        if !self.branch_commits().is_empty() {
            let older = (self.selected + 1..self.items.len())
                .find(|&index| matches!(self.items[index], TreeItem::Commit { .. }));
            return self.step_to_row(older);
        }
        self.select_commit(self.commit_offset.saturating_add(1))
    }

    fn step_to_row(&mut self, row: Option<usize>) -> Result<()> {
        if let Some(row) = row {
            self.selected = row;
            self.schedule_preview();
        }
        Ok(())
    }

    pub fn next_commit(&mut self) -> Result<()> {
        if !self.branch_commits().is_empty() {
            let newer = (0..self.selected)
                .rev()
                .find(|&index| matches!(self.items[index], TreeItem::Commit { .. }));
            return self.step_to_row(newer);
        }
        let Some(_) = self.selected_commit else {
            return Ok(());
        };
        if self.commit_offset == 0 {
            return self.return_to_worktree();
        }
        self.select_commit(self.commit_offset.saturating_sub(1))
    }

    pub fn commit_footer(&self) -> String {
        self.selected_commit.as_ref().map_or_else(
            || " Enter expand/collapse · → diff ".to_owned(),
            |commit| {
                let short = &commit.revision[..commit.revision.len().min(8)];
                format!(
                    " {label} · {short} {subject} · + newer · - older ",
                    label = self.commit_view_label(),
                    subject = commit.subject
                )
            },
        )
    }

    pub fn commit_view_label(&self) -> String {
        // A file under a commit row names that commit; otherwise `-`/`+` chose it.
        let offset = match self.items.get(self.selected) {
            Some(&TreeItem::File {
                commit: Some(offset),
                ..
            }) => offset,
            _ => self.commit_offset,
        };
        let relative = if offset == 0 {
            "HEAD".to_owned()
        } else {
            format!("HEAD~{}", offset)
        };
        match &self.branch_history {
            Some(history) if offset < history.commits.len() => format!(
                "{relative} · {}/{} commits since {}",
                history.commits.len() - offset,
                history.commits.len(),
                history.base
            ),
            _ => relative,
        }
    }

    fn select_commit(&mut self, offset: usize) -> Result<()> {
        let Some(commit) = self.repository.commit_at(offset)? else {
            return Ok(());
        };
        self.groups = self.repository.changes_for_commit(&commit)?;
        self.commit_offset = offset;
        self.selected_commit = Some(commit);
        self.rebuild_tree();
        self.selected = 0;
        self.diff_scroll = 0;
        self.diff_cursor = 0;
        self.selected_hunk = 0;
        self.refresh_diff()
    }

    fn return_to_worktree(&mut self) -> Result<()> {
        self.groups = self.repository.changes()?;
        self.commit_offset = 0;
        self.selected_commit = None;
        self.rebuild_tree();
        self.selected = 0;
        self.diff_scroll = 0;
        self.diff_cursor = 0;
        self.selected_hunk = 0;
        self.refresh_diff()
    }

    pub fn scroll_diff_down(&mut self) {
        self.diff_cursor = self.diff_cursor.saturating_add(1).min(
            self.max_diff_scroll
                .saturating_add(self.diff_viewport_rows.saturating_sub(1)),
        );
        self.keep_diff_cursor_visible();
    }

    pub fn scroll_diff_up(&mut self) {
        self.diff_cursor = self.diff_cursor.saturating_sub(1);
        self.keep_diff_cursor_visible();
    }

    pub fn scroll_diff_by(&mut self, rows: u16) {
        self.diff_cursor = self.diff_cursor.saturating_add(rows).min(
            self.max_diff_scroll
                .saturating_add(self.diff_viewport_rows.saturating_sub(1)),
        );
        self.keep_diff_cursor_visible();
    }

    pub(crate) fn set_diff_viewport(&mut self, max_diff_scroll: u16, viewport_rows: u16) {
        self.max_diff_scroll = max_diff_scroll;
        self.diff_viewport_rows = viewport_rows.max(1);
        self.diff_cursor = self
            .diff_cursor
            .min(max_diff_scroll.saturating_add(self.diff_viewport_rows.saturating_sub(1)));
        self.keep_diff_cursor_visible();
    }

    pub fn refresh_preview_if_due(&mut self) -> Result<()> {
        if self.preview_due.is_some_and(|due| Instant::now() >= due) {
            self.preview_due = None;
            self.refresh_diff()?;
        }
        Ok(())
    }

    pub fn force_preview(&mut self) -> Result<()> {
        if self.preview_due.take().is_some() {
            self.refresh_diff()?;
        }
        Ok(())
    }

    pub fn preview_pending(&self) -> bool {
        self.preview_due.is_some()
    }

    pub fn toggle_file_view(&mut self) {
        self.file_view = !self.file_view;
        if self.file_view && self.rendered_file.is_empty() {
            let extension = self.selected_extension().map(str::to_owned);
            self.rendered_file = render::highlighted_file(&self.file, extension.as_deref());
        }
        self.diff_cursor = if self.file_view {
            hunk_new_line_numbers(&self.diff)
                .get(self.selected_hunk)
                .copied()
                .unwrap_or(0) as u16
        } else {
            let line = hunk_line_numbers(&self.diff)
                .get(self.selected_hunk)
                .copied()
                .unwrap_or(0);
            to_row(self.row_for_line(line))
        };
        self.keep_diff_cursor_visible();
    }

    /// Lay the diff out for a pane `width` columns wide. Cheap, and only
    /// needed when the diff, the width or the split mode changes.
    pub fn relayout(&mut self, width: usize) {
        self.layout_width = width;
        let mode = if width == 0 {
            SplitMode::Unified
        } else {
            self.split_mode
        };
        if self.message_view {
            self.diff_rows = (0..self.diff.lines().count()).map(Row::Full).collect();
            self.layout_text = None;
            return;
        }
        self.diff_rows = layout::diff_rows(&self.diff, width, mode);
        let reshaped = self
            .diff_rows
            .iter()
            .any(|row| !matches!(row, Row::Full(_)));
        self.layout_text =
            reshaped.then(|| layout::display_text(&self.diff, &self.diff_rows, width));
    }

    pub(crate) fn layout_width(&self) -> usize {
        self.layout_width
    }

    /// Whether any diff lines currently share a display row.
    pub(crate) fn split_active(&self) -> bool {
        self.layout_text.is_some()
    }

    /// `s`: auto, unified, split, round again; the cursor stays on its line.
    pub fn cycle_split_mode(&mut self) {
        self.split_mode = self.split_mode.next();
        self.relayout_keeping_cursor(self.layout_width);
    }

    /// Called on every draw; only a new pane width changes the layout.
    pub(crate) fn fit_to_width(&mut self, width: usize) {
        if width != self.layout_width {
            self.relayout_keeping_cursor(width);
        }
    }

    fn relayout_keeping_cursor(&mut self, width: usize) {
        let line = self.line_for_row(usize::from(self.diff_cursor));
        self.relayout(width);
        if !self.file_view {
            self.diff_cursor = to_row(self.row_for_line(line));
            self.keep_diff_cursor_visible();
        }
    }

    /// Display row of diff line `line`; rows are lines when nothing is split.
    fn row_for_line(&self, line: usize) -> usize {
        match self.layout_text {
            Some(_) => layout::row_of_line(&self.diff_rows, line).unwrap_or(line),
            None => line,
        }
    }

    fn line_for_row(&self, row: usize) -> usize {
        match self.layout_text {
            Some(_) => layout::line_of_row(&self.diff_rows, row).unwrap_or(row),
            None => row,
        }
    }

    pub fn toggle_line_wrapping(&mut self) {
        self.wrap_lines = !self.wrap_lines;
        self.diff_scroll = 0;
        self.diff_cursor = 0;
    }

    pub fn increase_context(&mut self) -> Result<()> {
        self.change_context(1)
    }

    pub fn decrease_context(&mut self) -> Result<()> {
        self.change_context(-1)
    }

    fn change_context(&mut self, delta: isize) -> Result<()> {
        let context = (self.context_lines as isize + delta).clamp(0, 100) as usize;
        if context == self.context_lines || self.file_view {
            return Ok(());
        }
        let cursor_screen_row = self.diff_cursor.saturating_sub(self.diff_scroll);
        let cursor_line = self.line_for_row(usize::from(self.diff_cursor));
        let anchor = self.diff.lines().nth(cursor_line).map(str::to_owned);
        self.context_lines = context;
        self.refresh_diff()?;
        if let Some(anchor) = anchor
            && let Some(index) = self
                .diff
                .lines()
                .enumerate()
                .filter(|(_, line)| *line == anchor)
                .min_by_key(|(index, _)| index.abs_diff(cursor_line))
                .map(|(index, _)| index)
        {
            self.diff_cursor = to_row(self.row_for_line(index));
            self.diff_scroll = self.diff_cursor.saturating_sub(cursor_screen_row);
            self.keep_diff_cursor_visible();
        }
        Ok(())
    }

    pub fn begin_split_resize(&mut self, column: u16, terminal_width: u16) {
        self.resizing_split = true;
        self.resize_split(column, terminal_width);
    }

    pub fn update_split_resize(&mut self, column: u16, terminal_width: u16) {
        if self.resizing_split {
            self.resize_split(column, terminal_width);
        }
    }

    pub fn finish_split_resize(&mut self, column: u16, terminal_width: u16) {
        self.update_split_resize(column, terminal_width);
        self.resizing_split = false;
    }

    pub fn resizing_split(&self) -> bool {
        self.resizing_split
    }

    /// Width of the file pane: the dragged percentage of the terminal, but
    /// never wider than its longest row needs, so the diff gets the rest.
    pub fn tree_width(&self, terminal_width: u16) -> u16 {
        let dragged = terminal_width.saturating_mul(self.tree_width_percent) / 100;
        let longest = self
            .items
            .iter()
            .map(|item| item.depth() * 2 + 2 + item.label().width())
            .chain(self.branch_history.iter().flat_map(|history| {
                // Gutter and pointer, subject, " +a −r", " █": see `render::commit_list`.
                history.commits.iter().map(|c| {
                    let stats = format!(" +{} −{}", c.added, c.removed);
                    3 + c.commit.subject.width() + stats.width() + 2
                })
            }))
            .max()
            .unwrap_or(0);
        // Two border columns, plus two of air after the longest name so it
        // does not touch the divider.
        let chrome = 4;
        let content = u16::try_from(longest + chrome).unwrap_or(u16::MAX);
        content.max(MIN_TREE_WIDTH).min(dragged)
    }

    fn resize_split(&mut self, column: u16, terminal_width: u16) {
        if terminal_width == 0 {
            return;
        }
        self.tree_width_percent =
            ((u32::from(column) * 100 / u32::from(terminal_width)) as u16).clamp(15, 70);
    }

    pub fn begin_copy_selection(&mut self, visual_row: u16, column: u16, viewport_width: u16) {
        let point = self.copy_point(visual_row, column, viewport_width);
        self.copy_anchor = point;
        self.copy_cursor = point;
    }

    pub fn update_copy_selection(&mut self, visual_row: u16, column: u16, viewport_width: u16) {
        if self.copy_anchor.is_some() {
            self.copy_cursor = self.copy_point(visual_row, column, viewport_width);
        }
    }

    pub fn finish_copy_selection(
        &mut self,
        visual_row: u16,
        column: u16,
        viewport_width: u16,
    ) -> Option<String> {
        self.update_copy_selection(visual_row, column, viewport_width);
        let anchor = self.copy_anchor?;
        let (start, end) = match (self.copy_anchor.take(), self.copy_cursor.take()) {
            (Some(first), Some(second)) if first <= second => (first, second),
            (Some(first), Some(second)) => (second, first),
            _ => return None,
        };
        if !self.file_view
            && let Some(text) = self.split_copy(anchor, start, end)
        {
            return Some(text).filter(|text| !text.is_empty());
        }
        let lines = self.displayed_contents().split('\n').collect::<Vec<_>>();
        let first_line = lines.get(start.line)?;
        let last_line = lines.get(end.line)?;
        if start.line == end.line {
            return first_line
                .get(start.byte..end.byte)
                .map(str::to_owned)
                .filter(|text| !text.is_empty());
        }
        let mut copied = Vec::with_capacity(end.line - start.line + 1);
        copied.push(first_line.get(start.byte..)?.to_owned());
        copied.extend(
            lines
                .iter()
                .take(end.line)
                .skip(start.line + 1)
                .map(|line| (*line).to_owned()),
        );
        copied.push(last_line.get(..end.byte)?.to_owned());
        Some(copied.join("\n"))
    }

    /// Copy across split rows: the side the drag started on (left = old,
    /// right = new) supplies whole lines from each split row; full rows are
    /// cut at the selection ends as usual. `None` when no split row is
    /// selected, so the plain path handles it.
    fn split_copy(&self, anchor: CopyPoint, start: CopyPoint, end: CopyPoint) -> Option<String> {
        let display = self.layout_text.as_deref()?;
        let selected = |row: usize| self.diff_rows.get(row);
        let any_split =
            (start.line..=end.line).any(|row| matches!(selected(row), Some(Row::Split { .. })));
        if !any_split {
            return None;
        }
        let anchor_text = display.split('\n').nth(anchor.line).unwrap_or("");
        let anchor_column = anchor_text
            .get(..anchor.byte)
            .unwrap_or(anchor_text)
            .width();
        let new_side = anchor_column > half_widths(self.layout_width).0;
        let lines: Vec<&str> = self.diff.lines().collect();
        let mut copied = Vec::with_capacity(end.line - start.line + 1);
        for row in start.line..=end.line {
            match selected(row) {
                Some(Row::Split { old, new }) => {
                    if let Some(index) = if new_side { *new } else { *old } {
                        copied.push(lines[index].to_owned());
                    }
                }
                Some(Row::Full(index) | Row::Merged { shown: index, .. }) => {
                    let text = lines[*index];
                    let from = if row == start.line { start.byte } else { 0 };
                    let to = if row == end.line {
                        end.byte
                    } else {
                        text.len()
                    };
                    copied.push(text.get(from..to).unwrap_or_default().to_owned());
                }
                None => {}
            }
        }
        Some(copied.join("\n"))
    }

    /// The in-progress mouse selection as ordered `(line, byte)` ends, for painting.
    pub fn copy_selection(&self) -> Option<((usize, usize), (usize, usize))> {
        let (anchor, cursor) = (self.copy_anchor?, self.copy_cursor?);
        let (start, end) = if anchor <= cursor {
            (anchor, cursor)
        } else {
            (cursor, anchor)
        };
        Some(((start.line, start.byte), (end.line, end.byte)))
    }

    pub(crate) fn displayed_contents(&self) -> &str {
        if self.file_view {
            &self.file
        } else {
            self.layout_text.as_deref().unwrap_or(&self.diff)
        }
    }

    fn copy_point(&self, visual_row: u16, column: u16, viewport_width: u16) -> Option<CopyPoint> {
        let target_row = usize::from(self.diff_scroll) + usize::from(visual_row);
        let width = usize::from(viewport_width).max(1);
        let mut current_row = 0;
        let mut last = CopyPoint { line: 0, byte: 0 };
        for (line, text) in self.displayed_contents().split('\n').enumerate() {
            let rows = if self.wrap_lines {
                UnicodeWidthStr::width(text).max(1).div_ceil(width)
            } else {
                1
            };
            if target_row < current_row + rows {
                let wrapped_offset = if self.wrap_lines {
                    (target_row - current_row) * width
                } else {
                    0
                };
                return Some(CopyPoint {
                    line,
                    byte: byte_at_terminal_column(text, wrapped_offset + usize::from(column)),
                });
            }
            current_row += rows;
            last = CopyPoint {
                line,
                byte: text.len(),
            };
        }
        // Releasing below the text selects through to its end.
        Some(last)
    }

    fn keep_diff_cursor_visible(&mut self) {
        if self.diff_cursor < self.diff_scroll {
            self.diff_scroll = self.diff_cursor;
        }
        let last_visible = self
            .diff_scroll
            .saturating_add(self.diff_viewport_rows.saturating_sub(1));
        if self.diff_cursor > last_visible {
            self.diff_scroll = self
                .diff_cursor
                .saturating_sub(self.diff_viewport_rows.saturating_sub(1));
        }
        self.diff_scroll = self.diff_scroll.min(self.max_diff_scroll);
    }

    pub fn selected_change(&self) -> Option<&Change> {
        self.items.get(self.selected).and_then(TreeItem::change)
    }

    pub fn selected_is_container(&self) -> bool {
        matches!(self.items.get(self.selected), Some(TreeItem::Group { .. }))
    }

    pub fn next_hunk(&mut self) {
        let hunks = hunk_line_numbers(&self.diff);
        if hunks.is_empty() {
            return;
        }
        self.selected_hunk = (self.selected_hunk + 1) % hunks.len();
        self.scroll_to_selected_hunk(&hunks);
    }

    pub fn previous_hunk(&mut self) {
        let hunks = hunk_line_numbers(&self.diff);
        if hunks.is_empty() {
            return;
        }
        self.selected_hunk = (self.selected_hunk + hunks.len() - 1) % hunks.len();
        self.scroll_to_selected_hunk(&hunks);
    }

    pub fn stage_selected_hunk(&mut self) -> Result<()> {
        self.apply_selected_hunk(ChangeKind::Unstaged)
    }
    pub fn unstage_selected_hunk(&mut self) -> Result<()> {
        self.apply_selected_hunk(ChangeKind::Staged)
    }

    pub fn toggle_selected_hunk_stage(&mut self) -> Result<()> {
        match self.selected_kind() {
            Some(ChangeKind::Unstaged) => self.stage_selected_hunk(),
            Some(ChangeKind::Staged) => self.unstage_selected_hunk(),
            Some(ChangeKind::Untracked) => {
                let change = self
                    .selected_change()
                    .expect("selected kind requires selected change");
                self.repository.stage_file(&change.path)?;
                self.refresh()
            }
            Some(ChangeKind::LastCommit) | None => Ok(()),
        }
    }

    pub fn toggle_selected_tree_stage(&mut self) -> Result<()> {
        if matches!(self.items.get(self.selected), Some(TreeItem::Commit { .. })) {
            return Ok(());
        }
        if let Some(change) = self.selected_change().cloned() {
            match change.kind {
                ChangeKind::Unstaged | ChangeKind::Untracked => {
                    self.repository.stage_file(&change.path)?
                }
                ChangeKind::Staged => self.repository.unstage_file(&change.path)?,
                ChangeKind::LastCommit => return Ok(()),
            }
            return self.refresh();
        }
        let changes = self.container_changes();
        for change in changes {
            match change.kind {
                ChangeKind::Unstaged | ChangeKind::Untracked => {
                    self.repository.stage_file(&change.path)?
                }
                ChangeKind::Staged => self.repository.unstage_file(&change.path)?,
                ChangeKind::LastCommit => {}
            }
        }
        self.refresh()
    }

    fn apply_selected_hunk(&mut self, required_kind: ChangeKind) -> Result<()> {
        self.force_preview()?;
        let Some(change) = self.selected_change().cloned() else {
            return Ok(());
        };
        if change.kind != required_kind {
            return Ok(());
        }
        let patch = hunk_patch(&self.patch, self.selected_hunk)
            .context("the selected change has no text hunk")?;
        self.repository
            .apply_hunk(&patch, required_kind == ChangeKind::Staged)?;
        if required_kind == ChangeKind::Staged {
            self.repository.unstage_empty_added_file(&change.path)?;
        }
        self.refresh()
    }

    fn refresh_diff(&mut self) -> Result<()> {
        let branch_commit = |offset: usize| {
            self.branch_commits()
                .get(offset)
                .map(|commit| commit.commit.clone())
        };
        let (message_of, file_commit) = match self.items.get(self.selected) {
            Some(&TreeItem::Commit { offset, .. }) => (branch_commit(offset), None),
            Some(&TreeItem::File {
                commit: Some(offset),
                ..
            }) => (None, branch_commit(offset)),
            _ => (None, None),
        };
        self.message_view = message_of.is_some();
        if let Some(commit) = message_of {
            self.diff = expand_tabs(&self.repository.commit_message(&commit)?);
            self.file.clear();
            self.patch.clear();
            self.rendered_diff = render::highlighted_file(&self.diff, Some("md"));
            self.rendered_file.clear();
            self.relayout(self.layout_width);
            return Ok(());
        }
        let file_commit = file_commit.or_else(|| self.selected_commit.clone());
        match self.selected_change().cloned() {
            Some(change) => {
                let (diff, file) = if change.kind == ChangeKind::LastCommit {
                    if let Some(commit) = &file_commit {
                        (
                            self.repository
                                .diff_for_commit(&change, commit, self.context_lines)?,
                            self.repository
                                .file_contents_for_commit(&change, commit)
                                .unwrap_or_else(|error| error.to_string()),
                        )
                    } else {
                        (
                            self.repository.diff(&change, self.context_lines)?,
                            self.repository
                                .file_contents(&change)
                                .unwrap_or_else(|error| error.to_string()),
                        )
                    }
                } else {
                    (
                        self.repository.diff(&change, self.context_lines)?,
                        self.repository
                            .file_contents(&change)
                            .unwrap_or_else(|error| error.to_string()),
                    )
                };
                self.diff = expand_tabs(&diff);
                self.file = expand_tabs(&file);
                self.patch = diff;
            }
            None if self.items.is_empty() => {
                self.diff = "No changed files.\n\nMake a Git change, stage a file, or commit one to review it here.".to_owned();
                self.file.clear();
                self.patch.clear();
            }
            None => {
                self.diff = "Select a file to inspect its diff.".to_owned();
                self.file.clear();
                self.patch.clear();
            }
        };
        let extension = self.selected_extension().map(str::to_owned);
        self.rendered_diff = render::highlighted_diff(&self.diff, extension.as_deref());
        self.rendered_file.clear();
        self.relayout(self.layout_width);
        Ok(())
    }

    fn selected_extension(&self) -> Option<&str> {
        self.selected_change()
            .and_then(|change| change.path.extension())
            .and_then(|extension| extension.to_str())
    }

    fn schedule_preview(&mut self) {
        self.diff_scroll = 0;
        self.diff_cursor = 0;
        self.selected_hunk = 0;
        self.preview_due = Some(Instant::now() + PREVIEW_DEBOUNCE);
    }

    fn scroll_to_selected_hunk(&mut self, patch_hunks: &[usize]) {
        let line = if self.file_view {
            hunk_new_line_numbers(&self.diff)
                .get(self.selected_hunk)
                .copied()
        } else {
            patch_hunks
                .get(self.selected_hunk)
                .map(|&line| self.row_for_line(line))
        };
        self.diff_cursor = to_row(line.unwrap_or(0));
        self.keep_diff_cursor_visible();
    }

    fn container_changes(&self) -> Vec<Change> {
        let Some(item) = self.items.get(self.selected) else {
            return Vec::new();
        };
        let TreeItem::Group { label, .. } = item else {
            return Vec::new();
        };
        self.groups
            .iter()
            .find(|group| group.kind.label() == label)
            .map(|group| group.changes.clone())
            .unwrap_or_default()
    }

    fn rebuild_tree(&mut self) {
        self.items.clear();
        let on_branch = !self.branch_commits().is_empty();
        let groups = self.groups.clone();
        // On a branch its commit rows replace the LAST COMMIT group.
        for group in groups
            .into_iter()
            .filter(|group| !(on_branch && group.kind == ChangeKind::LastCommit))
        {
            let group_key =
                if group.kind == ChangeKind::LastCommit && self.selected_commit.is_some() {
                    self.commit_view_label()
                } else {
                    group.kind.label().to_owned()
                };
            let group_expanded = !self.expanded.contains(&group_key);
            self.items.push(TreeItem::Group {
                label: group_key.clone(),
                expanded: group_expanded,
            });
            if group_expanded {
                self.items
                    .extend(group.changes.into_iter().map(|change| TreeItem::File {
                        change,
                        commit: None,
                    }));
            }
        }
        let commits: Vec<(usize, String)> = self
            .branch_commits()
            .iter()
            .enumerate()
            .map(|(offset, c)| (offset, c.commit.revision.clone()))
            .collect();
        for (offset, revision) in commits {
            let expanded = self.expanded_commits.contains(&revision);
            self.items.push(TreeItem::Commit { offset, expanded });
            if let Some(files) = expanded.then(|| self.commit_files.get(&revision)).flatten() {
                self.items.extend(files.iter().map(|change| TreeItem::File {
                    change: change.clone(),
                    commit: Some(offset),
                }));
            }
        }
    }

    pub fn selected_kind(&self) -> Option<ChangeKind> {
        self.selected_change().map(|change| change.kind)
    }
}

/// A row index as the `u16` the cursor is kept in.
fn to_row(index: usize) -> u16 {
    u16::try_from(index).unwrap_or(u16::MAX)
}

pub fn hunk_line_numbers(diff: &str) -> Vec<usize> {
    diff.lines()
        .enumerate()
        .filter_map(|(index, line)| line.starts_with("@@ ").then_some(index))
        .collect()
}

pub fn hunk_new_line_numbers(diff: &str) -> Vec<usize> {
    diff.lines()
        .filter_map(|line| {
            let new_range = line.strip_prefix("@@ -")?.split_whitespace().nth(1)?;
            new_range
                .strip_prefix('+')?
                .split(',')
                .next()?
                .parse::<usize>()
                .ok()
                .map(|line| line.saturating_sub(1))
        })
        .collect()
}

pub fn hunk_patch(diff: &str, wanted: usize) -> Option<String> {
    let lines: Vec<_> = diff.lines().collect();
    let first_hunk = lines.iter().position(|line| line.starts_with("@@ "))?;
    let start = lines
        .iter()
        .enumerate()
        .skip(first_hunk)
        .filter(|(_, line)| line.starts_with("@@ "))
        .nth(wanted)?
        .0;
    let end = lines
        .iter()
        .enumerate()
        .skip(start + 1)
        .find_map(|(index, line)| line.starts_with("@@ ").then_some(index))
        .unwrap_or(lines.len());
    let mut patch = lines[..first_hunk].join("\n");
    patch.push('\n');
    patch.push_str(&lines[start..end].join("\n"));
    patch.push('\n');
    Some(patch)
}

fn byte_at_terminal_column(text: &str, target_column: usize) -> usize {
    let mut column = 0;
    for (byte, character) in text.char_indices() {
        if target_column <= column {
            return byte;
        }
        let width = UnicodeWidthChar::width(character).unwrap_or(0);
        if target_column < column + width {
            return byte;
        }
        column += width;
    }
    text.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::ChangeKind;
    use std::process::Command;

    /// A `feature` branch two commits ahead of a local `main`, with a staged
    /// file in the worktree when `dirty`.
    fn feature_branch_app(dirty: bool) -> (App, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .current_dir(path)
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(path.join("README.md"), "base\n").unwrap();
        git(&["add", "README.md"]);
        git(&["commit", "-q", "-m", "base"]);
        git(&["switch", "-q", "-c", "feature"]);
        std::fs::write(path.join("a.txt"), "one\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-q", "-m", "feat: first"]);
        std::fs::write(path.join("a.txt"), "one\ntwo\n").unwrap();
        git(&["add", "a.txt"]);
        git(&[
            "commit",
            "-q",
            "-m",
            "fix: second\n\nWhy it matters.\n\n- a bullet, not a deletion",
        ]);
        if dirty {
            std::fs::write(path.join("b.txt"), "staged\n").unwrap();
            git(&["add", "b.txt"]);
        }
        (App::open(Some(path.into())).unwrap(), directory)
    }

    fn commit_rows(app: &App) -> Vec<usize> {
        app.items
            .iter()
            .filter_map(|item| match item {
                TreeItem::Commit { offset, .. } => Some(*offset),
                _ => None,
            })
            .collect()
    }

    /// Move the selection as the arrow keys do, then settle the preview.
    fn select(app: &mut App, index: usize) {
        app.selected = index;
        app.schedule_preview();
        app.force_preview().unwrap();
    }

    #[test]
    fn branch_commits_follow_the_worktree_groups_newest_first() {
        let (app, _directory) = feature_branch_app(true);
        assert!(matches!(&app.items[0], TreeItem::Group { label, .. } if label == "STAGED"));
        assert!(matches!(
            &app.items[2],
            TreeItem::Commit {
                offset: 0,
                expanded: false
            }
        ));
        assert!(matches!(
            &app.items[3],
            TreeItem::Commit {
                offset: 1,
                expanded: false
            }
        ));
        assert_eq!(app.items.len(), 4);
    }

    #[test]
    fn a_clean_branch_lists_its_commits_instead_of_the_last_commit_group() {
        let (app, _directory) = feature_branch_app(false);
        assert_eq!(commit_rows(&app), [0, 1]);
        assert!(
            app.items
                .iter()
                .all(|item| !matches!(item, TreeItem::Group { .. }))
        );
    }

    #[test]
    fn a_selected_commit_shows_its_message_as_markdown() {
        let (mut app, _directory) = feature_branch_app(true);
        select(&mut app, 2);
        assert!(app.message_view);
        assert!(app.diff.starts_with("# fix: second\n"), "{:?}", app.diff);
        assert!(app.diff.contains("Why it matters."));
        assert!(app.diff_rows.iter().all(|row| matches!(row, Row::Full(_))));
        let bullet = app
            .rendered_diff
            .iter()
            .find(|line| line.spans.iter().any(|s| s.content.contains("a bullet")))
            .unwrap();
        assert!(
            bullet.spans.iter().all(|s| s.style.bg.is_none()),
            "a Markdown bullet is not a removed line"
        );
        select(&mut app, 1);
        assert!(!app.message_view, "a file shows its diff again");
    }

    #[test]
    fn expanding_a_commit_lists_its_files_and_shows_that_commits_diff() {
        let (mut app, _directory) = feature_branch_app(true);
        app.selected = 3;
        app.toggle_selected().unwrap();
        assert!(matches!(
            &app.items[3],
            TreeItem::Commit {
                offset: 1,
                expanded: true
            }
        ));
        assert!(matches!(
            &app.items[4],
            TreeItem::File { change, commit: Some(1) } if change.path == *"a.txt"
        ));
        select(&mut app, 4);
        assert!(app.diff.contains("+one"), "{}", app.diff);
        assert!(
            !app.diff.contains("+two"),
            "the older commit's own diff: {}",
            app.diff
        );
        assert_eq!(app.commit_view_label(), "HEAD~1 · 1/2 commits since main");
        app.selected = 3;
        app.toggle_selected().unwrap();
        assert_eq!(app.items.len(), 4, "collapses again");
    }

    #[test]
    fn staging_keys_leave_committed_items_alone() {
        let (mut app, directory) = feature_branch_app(true);
        app.selected = 2;
        app.toggle_selected().unwrap();
        for index in [2, 3] {
            select(&mut app, index);
            app.toggle_selected_tree_stage().unwrap();
            app.toggle_selected_hunk_stage().unwrap();
        }
        let staged = Command::new("git")
            .current_dir(directory.path())
            .args(["diff", "--cached", "--name-only"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&staged.stdout), "b.txt\n");
        assert_eq!(app.selected, 3, "the selection stays put");
    }

    #[test]
    fn minus_and_plus_step_between_commit_rows() {
        let (mut app, _directory) = feature_branch_app(true);
        app.selected = 1;
        app.previous_commit().unwrap();
        assert_eq!(app.selected, 2);
        app.previous_commit().unwrap();
        assert_eq!(app.selected, 3);
        app.previous_commit().unwrap();
        assert_eq!(app.selected, 3, "stops at the oldest");
        app.next_commit().unwrap();
        assert_eq!(app.selected, 2);
    }

    fn app_with_a_staged_file() -> (App, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        assert!(
            Command::new("git")
                .current_dir(directory.path())
                .arg("init")
                .status()
                .unwrap()
                .success()
        );
        let child_change = Change {
            path: "src/lib.rs".into(),
            kind: ChangeKind::Staged,
            status: 'A',
        };
        let mut app = App {
            repository: Repository::open(directory.path()).unwrap(),
            groups: vec![ChangeGroup {
                kind: ChangeKind::Staged,
                changes: vec![child_change],
            }],
            commit_offset: 0,
            selected_commit: None,
            branch_history: None,
            expanded_commits: std::collections::BTreeSet::new(),
            commit_files: std::collections::BTreeMap::new(),
            items: Vec::new(),
            selected: 1,
            patch: String::new(),
            diff: String::new(),
            file: String::new(),
            rendered_diff: Vec::new(),
            rendered_file: Vec::new(),
            split_mode: SplitMode::Auto,
            diff_rows: Vec::new(),
            layout_text: None,
            layout_width: 0,
            file_view: false,
            message_view: false,
            wrap_lines: false,
            context_lines: 3,
            preview_due: None,
            diff_scroll: 0,
            diff_cursor: 0,
            max_diff_scroll: 0,
            diff_viewport_rows: 1,
            selected_hunk: 0,
            focused_pane: Pane::Tree,
            should_quit: false,
            tree_width_percent: 31,
            expanded: std::collections::BTreeSet::new(),
            copy_anchor: None,
            copy_cursor: None,
            resizing_split: false,
        };
        app.rebuild_tree();
        (app, directory)
    }

    #[test]
    fn the_file_pane_widens_to_fit_commit_subjects() {
        let (mut app, _directory) = app_with_a_staged_file();
        let narrow = app.tree_width(300);
        let subject = "docs: a commit subject long enough to need the room";
        app.branch_history = Some(BranchHistory {
            base: "origin/main".to_owned(),
            commits: vec![crate::git::BranchCommit {
                commit: Commit {
                    revision: "0".repeat(40),
                    subject: subject.to_owned(),
                },
                added: 12,
                removed: 3,
                pushed: false,
            }],
            behind: 0,
        });
        let wide = app.tree_width(300);
        assert!(wide > narrow, "{wide} <= {narrow}");
        // Border, gutter and pointer, subject, " +12 −3", " █".
        assert!(usize::from(wide) >= 2 + 3 + subject.len() + 7 + 2, "{wide}");
        assert!(
            app.tree_width(100) <= 31,
            "still capped by the dragged share"
        );
    }

    #[test]
    fn file_items_are_labelled_with_their_relative_path() {
        let item = TreeItem::File {
            change: Change {
                path: "src/lib.rs".into(),
                kind: ChangeKind::Staged,
                status: 'A',
            },
            commit: None,
        };
        assert_eq!(item.label(), "src/lib.rs");
        assert_eq!(item.depth(), 1);
    }

    #[test]
    fn extracts_one_hunk_with_its_file_header() {
        let diff = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new\n@@ -4 +4 @@\n-before\n+after\n";
        let patch = hunk_patch(diff, 1).unwrap();
        assert!(patch.contains("--- a/a.rs\n+++ b/a.rs\n@@ -4 +4 @@"));
        assert!(!patch.contains("@@ -1 +1 @@"));
        assert_eq!(hunk_line_numbers(diff), vec![3, 6]);
        assert_eq!(hunk_new_line_numbers(diff), vec![0, 3]);
    }

    #[test]
    fn files_are_listed_flat_under_their_group() {
        let (app, _directory) = app_with_a_staged_file();
        assert_eq!(app.items.len(), 2);
        assert!(
            matches!(&app.items[1], TreeItem::File { change, .. } if change.path == *"src/lib.rs")
        );
    }

    #[test]
    fn pane_focus_can_switch_between_tree_and_diff() {
        let (mut app, _directory) = app_with_a_staged_file();
        app.focus_diff();
        assert_eq!(app.focused_pane, Pane::Diff);
        app.focus_tree();
        assert_eq!(app.focused_pane, Pane::Tree);
    }

    #[test]
    fn line_wrapping_toggle_resets_the_visual_scroll_position() {
        let (mut app, _directory) = app_with_a_staged_file();
        app.diff_scroll = 12;
        app.toggle_line_wrapping();
        assert!(app.wrap_lines);
        assert_eq!(app.diff_scroll, 0);
        app.toggle_line_wrapping();
        assert!(!app.wrap_lines);
    }

    #[test]
    fn diff_scrolling_stops_at_the_visible_content_boundaries() {
        let (mut app, _directory) = app_with_a_staged_file();
        app.set_diff_viewport(2, 2);
        app.scroll_diff_down();
        assert_eq!(app.diff_cursor, 1);
        assert_eq!(app.diff_scroll, 0);
        app.scroll_diff_down();
        assert_eq!(app.diff_cursor, 2);
        assert_eq!(app.diff_scroll, 1);
        for _ in 0..4 {
            app.scroll_diff_down();
        }
        assert_eq!(app.diff_cursor, 3);
        assert_eq!(app.diff_scroll, 2);
        app.scroll_diff_by(20);
        assert_eq!(app.diff_cursor, 3);
        assert_eq!(app.diff_scroll, 2);
        for _ in 0..4 {
            app.scroll_diff_up();
        }
        assert_eq!(app.diff_cursor, 0);
        assert_eq!(app.diff_scroll, 0);
    }

    #[test]
    fn tree_pane_is_no_wider_than_its_longest_row() {
        let (mut app, _directory) = app_with_a_staged_file();
        // "  A src/lib.rs" is 14 columns; the pane floor wins at any width.
        assert_eq!(app.tree_width(200), MIN_TREE_WIDTH);
        let long = "src/some/deeply/nested/module_name.rs";
        app.groups[0].changes[0].path = long.into();
        app.rebuild_tree();
        // row = 2 indent + 2 marker + 37 path, plus 2 border columns and
        // 2 columns of breathing room after the longest name
        assert_eq!(app.tree_width(200), 45);
        // The dragged percentage still caps it on a narrow terminal.
        assert_eq!(app.tree_width(100), 31);
    }

    #[test]
    fn panel_split_resize_is_clamped_to_usable_widths() {
        let (mut app, _directory) = app_with_a_staged_file();
        app.begin_split_resize(1, 100);
        assert_eq!(app.tree_width_percent, 15);
        app.update_split_resize(99, 100);
        assert_eq!(app.tree_width_percent, 70);
        app.finish_split_resize(40, 100);
        assert_eq!(app.tree_width_percent, 40);
        assert!(!app.resizing_split());
    }

    #[test]
    fn copy_selection_extracts_displayed_text() {
        let (mut app, _directory) = app_with_a_staged_file();
        app.diff = "alpha\nbeta".to_owned();
        app.begin_copy_selection(0, 1, 20);
        let copied = app.finish_copy_selection(1, 2, 20);
        assert_eq!(copied.as_deref(), Some("lpha\nbe"));
    }

    #[test]
    fn copy_selection_is_exposed_while_dragging_and_cleared_on_release() {
        let (mut app, _directory) = app_with_a_staged_file();
        app.diff = "alpha\nbeta".to_owned();
        assert_eq!(app.copy_selection(), None);
        app.begin_copy_selection(1, 2, 20);
        app.update_copy_selection(0, 1, 20);
        assert_eq!(app.copy_selection(), Some(((0, 1), (1, 2))));
        app.finish_copy_selection(0, 1, 20);
        assert_eq!(app.copy_selection(), None);
    }

    #[test]
    fn tab_indentation_is_shown_as_spaces_but_patched_with_tabs() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        assert!(
            Command::new("git")
                .current_dir(path)
                .arg("init")
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(
            path.join("main.go"),
            "func main() {\n\tif x {\n\t\tfoo()\n\t}\n}\n",
        )
        .unwrap();
        let mut app = App::open(Some(path.into())).unwrap();
        app.select_next().unwrap();
        app.force_preview().unwrap();
        assert!(app.diff.contains("+       foo()\n"), "{}", app.diff);
        assert!(app.file.contains("\n        foo()\n"), "{}", app.file);
        assert!(hunk_patch(&app.patch, 0).unwrap().contains("+\t\tfoo()\n"));
    }

    const SPLIT_DIFF: &str =
        "@@ -1,3 +1,3 @@\n ctx\n-old one\n-old two\n+new one\n+new two\n tail\n@@ -9 +9 @@\n-x\n+y";

    #[test]
    fn hunk_jumps_land_on_display_rows_when_blocks_are_split() {
        let (mut app, _directory) = app_with_a_staged_file();
        app.diff = SPLIT_DIFF.to_owned();
        app.relayout(41);
        app.set_diff_viewport(100, 40);
        app.next_hunk();
        // The second header is diff line 7, but the two split rows above it
        // each carry two lines, so it is display row 5.
        assert_eq!(app.diff_cursor, 5);
        app.cycle_split_mode();
        assert_eq!(app.split_mode, SplitMode::Unified);
        assert_eq!(app.diff_cursor, 7, "the cursor stays on the same line");
    }

    #[test]
    fn copying_from_the_right_half_of_split_rows_takes_the_new_side() {
        let (mut app, _directory) = app_with_a_staged_file();
        app.diff = SPLIT_DIFF.to_owned();
        app.relayout(41);
        app.set_diff_viewport(100, 40);
        app.begin_copy_selection(2, 25, 41);
        let copied = app.finish_copy_selection(3, 30, 41);
        assert_eq!(copied.as_deref(), Some("+new one\n+new two"));
        app.begin_copy_selection(2, 3, 41);
        let copied = app.finish_copy_selection(3, 3, 41);
        assert_eq!(copied.as_deref(), Some("-old one\n-old two"));
    }

    #[test]
    fn releasing_below_the_content_selects_to_the_end_of_the_text() {
        let (mut app, _directory) = app_with_a_staged_file();
        app.diff = "alpha\nbeta".to_owned();
        app.begin_copy_selection(0, 0, 20);
        let copied = app.finish_copy_selection(99, 0, 20);
        assert_eq!(copied.as_deref(), Some("alpha\nbeta"));
    }

    #[test]
    fn status_groups_open_and_close_with_enter() {
        let (mut app, _directory) = app_with_a_staged_file();
        app.selected = 0;
        app.toggle_selected().unwrap();
        assert_eq!(app.items.len(), 1);
        assert!(matches!(
            app.items[0],
            TreeItem::Group {
                expanded: false,
                ..
            }
        ));
        app.toggle_selected().unwrap();
        assert_eq!(app.items.len(), 2);
        assert!(matches!(
            app.items[0],
            TreeItem::Group { expanded: true, .. }
        ));
    }

    #[test]
    fn down_selects_an_untracked_file_inside_a_directory() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        assert!(
            Command::new("git")
                .current_dir(path)
                .arg("init")
                .status()
                .unwrap()
                .success()
        );
        std::fs::create_dir(path.join("src")).unwrap();
        std::fs::write(path.join("src/Main.lean"), "#check Nat\n").unwrap();
        let mut app = App::open(Some(path.into())).unwrap();
        app.select_next().unwrap();
        assert!(matches!(
            app.items[app.selected],
            TreeItem::File { ref change, .. } if change.path == *"src/Main.lean"
        ));
    }

    #[test]
    fn tree_stage_toggle_unstages_the_entire_selected_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        for args in [
            &["init"][..],
            &["config", "user.email", "test@example.com"],
            &["config", "user.name", "Test"],
        ] {
            assert!(
                Command::new("git")
                    .current_dir(path)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        std::fs::write(path.join("README.md"), "first\nsecond\nthird\n").unwrap();
        for args in [
            &["add", "README.md"][..],
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "initial",
            ],
        ] {
            assert!(
                Command::new("git")
                    .current_dir(path)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        std::fs::write(path.join("README.md"), "changed\nsecond\nreplacement\n").unwrap();
        assert!(
            Command::new("git")
                .current_dir(path)
                .args(["add", "README.md"])
                .status()
                .unwrap()
                .success()
        );

        let mut app = App::open(Some(path.into())).unwrap();
        app.select_next().unwrap();
        assert_eq!(app.selected_kind(), Some(ChangeKind::Staged));
        app.toggle_selected_tree_stage().unwrap();
        assert!(app.items.iter().all(|item| {
            !matches!(
                item,
                TreeItem::File { change, .. } if change.kind == ChangeKind::Staged
            )
        }));
        assert!(app.items.iter().any(|item| {
            matches!(
                item,
                TreeItem::File { change, .. }
                    if change.kind == ChangeKind::Unstaged && change.path == *"README.md"
            )
        }));
    }

    #[test]
    fn unstaging_the_last_hunk_of_a_new_file_removes_its_empty_index_entry() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        assert!(
            Command::new("git")
                .current_dir(path)
                .arg("init")
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(path.join("README.md"), "new file\n").unwrap();
        assert!(
            Command::new("git")
                .current_dir(path)
                .args(["add", "README.md"])
                .status()
                .unwrap()
                .success()
        );

        let mut app = App::open(Some(path.into())).unwrap();
        app.select_next().unwrap();
        assert_eq!(app.selected_kind(), Some(ChangeKind::Staged));
        app.unstage_selected_hunk().unwrap();
        assert!(app.items.iter().all(|item| {
            !matches!(
                item,
                TreeItem::File { change, .. } if change.kind == ChangeKind::Staged
            )
        }));
        assert!(app.items.iter().any(|item| {
            matches!(
                item,
                TreeItem::File { change, .. }
                    if change.kind == ChangeKind::Untracked && change.path == *"README.md"
            )
        }));
    }
}
