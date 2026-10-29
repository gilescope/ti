use crate::{
    git::{Change, ChangeGroup, ChangeKind, Commit, Folder, Repository},
    render,
};
use anyhow::{Context, Result};
use ratatui::text::Line;
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(125);

#[derive(Debug, Clone)]
pub enum TreeItem {
    Group {
        label: String,
        expanded: bool,
    },
    Folder {
        label: String,
        expanded: bool,
        depth: usize,
        key: String,
    },
    File {
        change: Change,
        depth: usize,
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
            Self::Group { label, .. } | Self::Folder { label, .. } => label,
            Self::File { change, .. } => change
                .path
                .file_name()
                .and_then(|p| p.to_str())
                .unwrap_or("<non-UTF-8 path>"),
        }
    }

    pub fn depth(&self) -> usize {
        match self {
            Self::Group { .. } => 0,
            Self::Folder { depth, .. } | Self::File { depth, .. } => *depth,
        }
    }

    pub fn change(&self) -> Option<&Change> {
        match self {
            Self::File { change, .. } => Some(change),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub struct App {
    pub repository: Repository,
    groups: Vec<ChangeGroup>,
    commit_offset: usize,
    pub selected_commit: Option<Commit>,
    pub items: Vec<TreeItem>,
    pub selected: usize,
    pub diff: String,
    pub file: String,
    /// Syntax-highlighted lines are prepared only when the selected file changes,
    /// never as part of the terminal's redraw loop.
    pub rendered_diff: Vec<Line<'static>>,
    pub rendered_file: Vec<Line<'static>>,
    pub file_view: bool,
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
        let mut app = Self {
            repository,
            groups,
            commit_offset: 0,
            selected_commit,
            items: Vec::new(),
            selected: 0,
            diff: String::new(),
            file: String::new(),
            rendered_diff: Vec::new(),
            rendered_file: Vec::new(),
            file_view: false,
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
        app.refresh_diff()?;
        Ok(app)
    }

    pub fn refresh(&mut self) -> Result<()> {
        self.groups = self.repository.changes()?;
        self.commit_offset = 0;
        self.selected_commit = self
            .groups
            .iter()
            .any(|group| group.kind == ChangeKind::LastCommit)
            .then(|| self.repository.commit_at(0))
            .transpose()?
            .flatten();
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
                TreeItem::Folder { key, .. } => {
                    let key = key.clone();
                    if self.expanded.contains(&key) {
                        self.expanded.remove(&key);
                    } else {
                        self.expanded.insert(key);
                    }
                    self.rebuild_tree();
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
                TreeItem::Folder { key, .. } => {
                    self.expanded.remove(key);
                    self.rebuild_tree();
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

    pub fn focus_diff(&mut self) {
        self.focused_pane = Pane::Diff;
    }

    pub fn focus_tree(&mut self) {
        self.focused_pane = Pane::Tree;
    }

    pub fn previous_commit(&mut self) -> Result<()> {
        self.select_commit(self.commit_offset.saturating_add(1))
    }

    pub fn next_commit(&mut self) -> Result<()> {
        self.select_commit(self.commit_offset.saturating_sub(1))
    }

    pub fn commit_footer(&self) -> String {
        self.selected_commit.as_ref().map_or_else(
            || " Enter expand/collapse · → diff ".to_owned(),
            |commit| {
                let short = &commit.revision[..commit.revision.len().min(8)];
                format!(
                    " {short} {subject} · + newer · - older ",
                    subject = commit.subject
                )
            },
        )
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
            hunk_line_numbers(&self.diff)
                .get(self.selected_hunk)
                .copied()
                .unwrap_or(0) as u16
        };
        self.keep_diff_cursor_visible();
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
        let anchor = self
            .diff
            .lines()
            .nth(usize::from(self.diff_cursor))
            .map(str::to_owned);
        self.context_lines = context;
        self.refresh_diff()?;
        if let Some(anchor) = anchor
            && let Some(index) = self
                .diff
                .lines()
                .enumerate()
                .filter(|(_, line)| *line == anchor)
                .min_by_key(|(index, _)| index.abs_diff(usize::from(self.diff_cursor)))
                .map(|(index, _)| index)
        {
            self.diff_cursor = index.min(usize::from(u16::MAX)) as u16;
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
        let (start, end) = match (self.copy_anchor.take(), self.copy_cursor.take()) {
            (Some(first), Some(second)) if first <= second => (first, second),
            (Some(first), Some(second)) => (second, first),
            _ => return None,
        };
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

    fn displayed_contents(&self) -> &str {
        if self.file_view {
            &self.file
        } else {
            &self.diff
        }
    }

    fn copy_point(&self, visual_row: u16, column: u16, viewport_width: u16) -> Option<CopyPoint> {
        let target_row = usize::from(self.diff_scroll) + usize::from(visual_row);
        let width = usize::from(viewport_width).max(1);
        let mut current_row = 0;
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
        }
        None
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
        matches!(
            self.items.get(self.selected),
            Some(TreeItem::Group { .. } | TreeItem::Folder { .. })
        )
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
        let patch = hunk_patch(&self.diff, self.selected_hunk)
            .context("the selected change has no text hunk")?;
        self.repository
            .apply_hunk(&patch, required_kind == ChangeKind::Staged)?;
        if required_kind == ChangeKind::Staged {
            self.repository.unstage_empty_added_file(&change.path)?;
        }
        self.refresh()
    }

    fn refresh_diff(&mut self) -> Result<()> {
        match self.selected_change().cloned() {
            Some(change) => {
                let (diff, file) = if change.kind == ChangeKind::LastCommit {
                    if let Some(commit) = &self.selected_commit {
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
                self.diff = diff;
                self.file = file;
            }
            None if self.items.is_empty() => {
                self.diff = "No changed files.\n\nMake a Git change, stage a file, or commit one to review it here.".to_owned();
                self.file.clear();
            }
            None => {
                self.diff = "Select a file to inspect its diff.".to_owned();
                self.file.clear();
            }
        };
        let extension = self.selected_extension().map(str::to_owned);
        self.rendered_diff = render::highlighted_diff(&self.diff, extension.as_deref());
        self.rendered_file.clear();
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
            patch_hunks.get(self.selected_hunk).copied()
        };
        self.diff_cursor = line.unwrap_or(0).min(usize::from(u16::MAX)) as u16;
        self.keep_diff_cursor_visible();
    }

    fn container_changes(&self) -> Vec<Change> {
        let Some(item) = self.items.get(self.selected) else {
            return Vec::new();
        };
        let key = match item {
            TreeItem::Group { label, .. } => label.as_str(),
            TreeItem::Folder { key, .. } => key.as_str(),
            TreeItem::File { .. } => return Vec::new(),
        };
        let (group_label, relative_path) = key.split_once('/').unwrap_or((key, ""));
        self.groups
            .iter()
            .find(|group| group.kind.label() == group_label)
            .map(|group| {
                let mut changes = Vec::new();
                collect_changes(&group.root, &mut changes);
                changes
                    .into_iter()
                    .filter(|change| {
                        relative_path.is_empty() || change.path.starts_with(relative_path)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn rebuild_tree(&mut self) {
        self.items.clear();
        let groups = self.groups.clone();
        for group in groups {
            let group_key = group.kind.label().to_owned();
            let group_expanded = !self.expanded.contains(&group_key);
            self.items.push(TreeItem::Group {
                label: group.kind.label().to_owned(),
                expanded: group_expanded,
            });
            if group_expanded {
                self.flatten_folder(&group.root, 1, &group_key);
            }
        }
    }

    fn flatten_folder(&mut self, folder: &Folder, depth: usize, prefix: &str) {
        for (name, child) in &folder.folders {
            let key = format!("{prefix}/{name}");
            let expanded = self.expanded.contains(&key);
            self.items.push(TreeItem::Folder {
                label: name.clone(),
                expanded,
                depth,
                key: key.clone(),
            });
            if expanded {
                self.flatten_folder(child, depth + 1, &key);
            }
        }
        for change in &folder.changes {
            self.items.push(TreeItem::File {
                change: change.clone(),
                depth,
            });
        }
    }

    pub fn selected_kind(&self) -> Option<ChangeKind> {
        self.selected_change().map(|change| change.kind)
    }
}

fn collect_changes(folder: &Folder, changes: &mut Vec<Change>) {
    changes.extend(folder.changes.iter().cloned());
    for folder in folder.folders.values() {
        collect_changes(folder, changes);
    }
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
    use std::{collections::BTreeMap, process::Command};

    fn app_with_a_collapsed_folder() -> (App, tempfile::TempDir) {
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
        };
        let child = Folder {
            name: "src".into(),
            folders: BTreeMap::new(),
            changes: vec![child_change],
        };
        let root = Folder {
            name: "STAGED".into(),
            folders: BTreeMap::from([("src".into(), child)]),
            changes: Vec::new(),
        };
        let mut app = App {
            repository: Repository::open(directory.path()).unwrap(),
            groups: vec![ChangeGroup {
                kind: ChangeKind::Staged,
                root,
            }],
            commit_offset: 0,
            selected_commit: None,
            items: Vec::new(),
            selected: 1,
            diff: String::new(),
            file: String::new(),
            rendered_diff: Vec::new(),
            rendered_file: Vec::new(),
            file_view: false,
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
    fn tree_items_expose_file_names_and_depth() {
        let item = TreeItem::File {
            change: Change {
                path: "src/lib.rs".into(),
                kind: ChangeKind::Staged,
            },
            depth: 2,
        };
        assert_eq!(item.label(), "lib.rs");
        assert_eq!(item.depth(), 2);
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
    fn enter_expands_a_folder_and_reveals_its_indented_children() {
        let (mut app, _directory) = app_with_a_collapsed_folder();
        assert_eq!(app.items.len(), 2);
        app.toggle_selected().unwrap();
        assert!(matches!(app.items[2], TreeItem::File { depth: 2, .. }));
    }

    #[test]
    fn pane_focus_can_switch_between_tree_and_diff() {
        let (mut app, _directory) = app_with_a_collapsed_folder();
        app.focus_diff();
        assert_eq!(app.focused_pane, Pane::Diff);
        app.focus_tree();
        assert_eq!(app.focused_pane, Pane::Tree);
    }

    #[test]
    fn line_wrapping_toggle_resets_the_visual_scroll_position() {
        let (mut app, _directory) = app_with_a_collapsed_folder();
        app.diff_scroll = 12;
        app.toggle_line_wrapping();
        assert!(app.wrap_lines);
        assert_eq!(app.diff_scroll, 0);
        app.toggle_line_wrapping();
        assert!(!app.wrap_lines);
    }

    #[test]
    fn diff_scrolling_stops_at_the_visible_content_boundaries() {
        let (mut app, _directory) = app_with_a_collapsed_folder();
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
    fn panel_split_resize_is_clamped_to_usable_widths() {
        let (mut app, _directory) = app_with_a_collapsed_folder();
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
        let (mut app, _directory) = app_with_a_collapsed_folder();
        app.diff = "alpha\nbeta".to_owned();
        app.begin_copy_selection(0, 1, 20);
        let copied = app.finish_copy_selection(1, 2, 20);
        assert_eq!(copied.as_deref(), Some("lpha\nbe"));
    }

    #[test]
    fn status_groups_open_and_close_with_enter() {
        let (mut app, _directory) = app_with_a_collapsed_folder();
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
    fn down_selects_an_untracked_file_after_its_directory_is_opened() {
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
        assert!(matches!(app.items[app.selected], TreeItem::Folder { .. }));
        app.toggle_selected().unwrap();
        app.select_next().unwrap();
        assert!(matches!(
            app.items[app.selected],
            TreeItem::File { ref change, .. } if change.path == *"src/Main.lean"
        ));
    }

    #[test]
    fn down_does_not_open_a_collapsed_directory() {
        let (mut app, _directory) = app_with_a_collapsed_folder();
        app.select_next().unwrap();
        assert_eq!(app.items.len(), 2);
        assert!(matches!(app.items[app.selected], TreeItem::Folder { .. }));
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
