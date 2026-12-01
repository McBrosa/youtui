use std::io::{self, Write};

use anyhow::Result;
use crossterm::{
    cursor::{Hide, MoveTo},
    execute, queue,
    terminal::{
        BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
        disable_raw_mode, enable_raw_mode,
    },
};
use ratatui::{Terminal, backend::CrosstermBackend};

pub type Tui = Terminal<CrosstermBackend<TerminalOutput>>;

pub struct TerminalOutput(io::Stdout);

impl Write for TerminalOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .write(bytes)
            .or_else(|error| ignore_hangup(error, bytes.len()))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush().or_else(|error| ignore_hangup(error, ()))
    }
}

fn ignore_hangup<T>(error: io::Error, fallback: T) -> io::Result<T> {
    // Ratatui attempts to restore the cursor during teardown even after the
    // terminal is gone. Treat writes to that closed terminal as discarded.
    if disconnected(libc::STDOUT_FILENO) {
        Ok(fallback)
    } else {
        Err(error)
    }
}

pub fn disconnected(fd: std::os::fd::RawFd) -> bool {
    let mut terminal = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // macOS PTYs need POLLIN to report a hangup.
    // SAFETY: the descriptor is initialized and poll does not consume input.
    let ready = unsafe { libc::poll(&mut terminal, 1, 0) };
    ready > 0 && terminal.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}

pub fn init_terminal() -> Result<Tui> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    if let Err(error) = execute!(stdout, EnterAlternateScreen) {
        // EnterAlternateScreen may have written part of its escape sequence
        // before returning an error, so make both rollback attempts.
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        let _ = disable_raw_mode();
        return Err(error.into());
    }

    let backend = CrosstermBackend::new(TerminalOutput(stdout));
    match Terminal::new(backend) {
        Ok(terminal) => Ok(terminal),
        Err(error) => {
            // No TerminalGuard exists yet on this path.
            let _ = execute!(io::stdout(), LeaveAlternateScreen);
            let _ = disable_raw_mode();
            Err(error.into())
        }
    }
}

/// Let the terminal present the new frame after all graphics and text writes finish.
pub fn draw_synchronized(
    terminal: &mut Tui,
    draw: impl FnOnce(&mut Tui) -> Result<()>,
) -> Result<()> {
    queue!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
    let drawn = draw(terminal);
    // Close the update even if drawing failed, so the terminal can repaint.
    let end = execute!(terminal.backend_mut(), EndSynchronizedUpdate);
    drawn?;
    end?;
    Ok(())
}

/// mpv's Kitty output repositions the real terminal cursor for each frame.
/// Ratatui normally assumes nobody else touched it, so force a known origin
/// before every TUI diff while that output is active.
pub fn resync_cursor(terminal: &mut Tui) -> Result<()> {
    queue!(terminal.backend_mut(), MoveTo(0, 0), Hide)?;
    Ok(())
}

/// Write an already complete terminal-protocol packet through the same
/// stdout owner Ratatui uses. Native mpv output is captured and forwarded
/// here so its cursor and Kitty escapes cannot interleave with a TUI diff.
pub fn write_raw(terminal: &mut Tui, bytes: &[u8]) -> Result<()> {
    terminal.backend_mut().write_all(bytes)?;
    Ok(())
}

pub fn restore_terminal(terminal: &mut Tui) -> Result<()> {
    // Evaluate every cleanup operation before propagating the first error. A
    // failed raw-mode call must not prevent us from restoring the screen and
    // cursor (and vice versa).
    let cursor_result = terminal.show_cursor();
    let screen_result = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let raw_mode_result = disable_raw_mode();

    cursor_result?;
    screen_result?;
    raw_mode_result?;
    Ok(())
}

pub struct TerminalGuard {
    terminal: Tui,
}

impl TerminalGuard {
    pub fn new(terminal: Tui) -> Self {
        Self { terminal }
    }

    pub fn get_mut(&mut self) -> &mut Tui {
        &mut self.terminal
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = restore_terminal(&mut self.terminal);
    }
}
