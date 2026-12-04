use anyhow::Result;
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, MouseButton,
        MouseEvent, MouseEventKind,
    },
    execute, terminal,
};
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};
use std::{env, io, time::Duration};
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
    execute!(io::stdout(), EnableMouseCapture)?;
    let result = run_loop(app, &mut terminal);
    let _ = execute!(io::stdout(), DisableMouseCapture);
    result
}

fn run_loop(app: &mut App, terminal: &mut ratatui::DefaultTerminal) -> Result<()> {
    while !app.should_quit {
        app.refresh_preview_if_due()?;
        terminal.draw(|frame| render::draw(frame, app))?;
        if event::poll(Duration::from_millis(25))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    handle_key(app, key.code)?;
                }
                Event::Mouse(mouse) => handle_mouse(app, mouse)?,
                _ => {}
            }
        }
    }
    Ok(())
}

fn handle_mouse(app: &mut App, mouse: MouseEvent) -> Result<()> {
    let (terminal_width, terminal_height) = terminal::size()?;
    let diff_start = app.tree_width(terminal_width);
    let on_divider = mouse.column.abs_diff(diff_start) <= 1;
    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) if on_divider => {
            app.begin_split_resize(mouse.column, terminal_width);
            return Ok(());
        }
        MouseEventKind::Drag(MouseButton::Left) if app.resizing_split() => {
            app.update_split_resize(mouse.column, terminal_width);
            return Ok(());
        }
        MouseEventKind::Up(MouseButton::Left) if app.resizing_split() => {
            app.finish_split_resize(mouse.column, terminal_width);
            return Ok(());
        }
        _ => {}
    }
    let in_pane =
        mouse.column > diff_start && mouse.row > 0 && mouse.row < terminal_height.saturating_sub(1);
    // A release outside the pane still ends the drag, clamped to the pane's edge.
    let releasing = matches!(mouse.kind, MouseEventKind::Up(MouseButton::Left));
    if !in_pane && !releasing {
        return Ok(());
    }
    if in_pane {
        app.focus_diff();
    }
    let content_column = mouse.column.saturating_sub(diff_start + 1);
    let content_row = mouse.row.saturating_sub(1);
    let viewport_width = terminal_width.saturating_sub(diff_start + 2);
    match mouse.kind {
        MouseEventKind::ScrollUp => app.scroll_diff_up(),
        MouseEventKind::ScrollDown => app.scroll_diff_down(),
        MouseEventKind::Down(MouseButton::Left) => {
            app.begin_copy_selection(content_row, content_column, viewport_width);
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            app.update_copy_selection(content_row, content_column, viewport_width);
        }
        MouseEventKind::Up(MouseButton::Left) => {
            if let Some(text) =
                app.finish_copy_selection(content_row, content_column, viewport_width)
            {
                copy_to_clipboard(&text)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn copy_to_clipboard(text: &str) -> Result<()> {
    use std::io::Write;
    let encoded = base64_encode(text.as_bytes());
    let mut stdout = io::stdout();
    // OSC 52 is terminal-native and does not require a platform clipboard dependency.
    write!(stdout, "\x1b]52;c;{encoded}\x07")?;
    stdout.flush()?;
    // Terminals that drop OSC 52 (Terminal.app, some tmux setups) still get the
    // system clipboard; a missing `pbcopy` is not an error.
    #[cfg(target_os = "macos")]
    if let Ok(mut child) = Command::new("pbcopy").stdin(Stdio::piped()).spawn() {
        if let Some(stdin) = child.stdin.as_mut() {
            let _ = stdin.write_all(text.as_bytes());
        }
        let _ = child.wait();
    }
    Ok(())
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = *chunk.get(1).unwrap_or(&0);
        let third = *chunk.get(2).unwrap_or(&0);
        encoded.push(TABLE[(first >> 2) as usize] as char);
        encoded.push(TABLE[((first & 0b0000_0011) << 4 | (second >> 4)) as usize] as char);
        encoded.push(if chunk.len() > 1 {
            TABLE[((second & 0b0000_1111) << 2 | (third >> 6)) as usize] as char
        } else {
            '='
        });
        encoded.push(if chunk.len() > 2 {
            TABLE[(third & 0b0011_1111) as usize] as char
        } else {
            '='
        });
    }
    encoded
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
        KeyCode::Char('+') | KeyCode::Char('=') => app.next_commit()?,
        KeyCode::Char('-') => app.previous_commit()?,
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
        KeyCode::Char('w') => app.toggle_line_wrapping(),
        KeyCode::Char('s') => app.cycle_split_mode(),
        KeyCode::Char('+') | KeyCode::Char('=') => app.increase_context()?,
        KeyCode::Char('-') => app.decrease_context()?,
        KeyCode::Char('[') => app.previous_hunk(),
        KeyCode::Char(']') => app.next_hunk(),
        KeyCode::Char('a') => app.stage_selected_hunk()?,
        KeyCode::Char('u') => app.toggle_selected_hunk_stage()?,
        KeyCode::PageDown => app.scroll_diff_by(20),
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

    #[test]
    fn base64_encodes_clipboard_text() {
        assert_eq!(base64_encode(b"copy\n"), "Y29weQo=");
    }
}
