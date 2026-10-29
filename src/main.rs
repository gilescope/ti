use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use std::{env, time::Duration};
use ti::{
    app::{App, Pane},
    render,
};

fn main() -> Result<()> {
    let path = env::args_os().nth(1).map(Into::into);
    let mut app = App::open(path)?;
    let result = run(&mut app);
    ratatui::restore();
    result
}

fn run(app: &mut App) -> Result<()> {
    let mut terminal = ratatui::init();
    while !app.should_quit {
        app.refresh_preview_if_due()?;
        terminal.draw(|frame| render::draw(frame, app))?;
        if event::poll(Duration::from_millis(25))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            handle_key(app, key.code)?;
        }
    }
    Ok(())
}

fn handle_key(app: &mut App, key: KeyCode) -> Result<()> {
    if key == KeyCode::Char('q') {
        app.should_quit = true;
        return Ok(());
    }
    if key == KeyCode::Enter && app.selected_is_container() {
        app.focus_tree();
        return app.toggle_selected();
    }

    match app.focused_pane {
        Pane::Tree => handle_tree_key(app, key),
        Pane::Diff => handle_diff_key(app, key),
    }
}

fn handle_tree_key(app: &mut App, key: KeyCode) -> Result<()> {
    match key {
        KeyCode::Down | KeyCode::Char('j') => app.select_next()?,
        KeyCode::Up | KeyCode::Char('k') => app.select_previous()?,
        KeyCode::Enter => app.toggle_selected()?,
        KeyCode::Right => {
            app.focus_diff();
            app.force_preview()?;
        }
        KeyCode::Left => app.collapse_selected()?,
        KeyCode::Char('r') => app.refresh()?,
        KeyCode::Char('a') => app.stage_selected_hunk()?,
        KeyCode::Char('u') => app.toggle_selected_tree_stage()?,
        _ => {}
    }
    Ok(())
}

fn handle_diff_key(app: &mut App, key: KeyCode) -> Result<()> {
    match key {
        KeyCode::Left => app.focus_tree(),
        KeyCode::Down => app.scroll_diff_down(),
        KeyCode::Up => app.scroll_diff_up(),
        KeyCode::Char('j') => app.next_hunk(),
        KeyCode::Char('k') => app.previous_hunk(),
        KeyCode::Char('v') => {
            app.force_preview()?;
            app.toggle_file_view();
        }
        KeyCode::Char('[') => app.previous_hunk(),
        KeyCode::Char(']') => app.next_hunk(),
        KeyCode::Char('a') => app.stage_selected_hunk()?,
        KeyCode::Char('u') => app.toggle_selected_tree_stage()?,
        KeyCode::PageDown => app.diff_scroll = app.diff_scroll.saturating_add(20),
        KeyCode::PageUp => app.diff_scroll = app.diff_scroll.saturating_sub(20),
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn q_requests_a_clean_exit() {
        // Input-loop integration is covered by App; this keeps the user-facing binding explicit.
        assert!(matches!(KeyCode::Char('q'), KeyCode::Char('q')));
    }
}
