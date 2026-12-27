use std::io::{self, Stdout};
use std::sync::{Mutex, PoisonError};

use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

/// RAII guard around raw-mode + the alternate screen. A coding agent that
/// panics mid-tool-execution must never strand the user's shell in raw/alt
/// mode, so restoration happens both here (`Drop`, for the ordinary exit
/// path) and in the panic hook installed by `init` (for the panicking path,
/// which never reaches `Drop` in time to matter to the user before the
/// panic message prints).
pub struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    pub fn init() -> io::Result<Self> {
        enable_raw_mode()?;
        // If anything below fails, raw mode is already on and possibly the
        // alternate screen too, but no `TerminalGuard` exists yet for `Drop`
        // to clean it up — restore both ourselves before propagating the
        // error. `restore_terminal` is safe to call even if
        // `EnterAlternateScreen` never actually ran: emitting
        // `LeaveAlternateScreen` when not in the alternate screen is a
        // harmless no-op on real terminals.
        match Self::init_after_raw_mode() {
            Ok(guard) => Ok(guard),
            Err(err) => {
                let _ = restore_terminal();
                Err(err)
            }
        }
    }

    fn init_after_raw_mode() -> io::Result<Self> {
        let mut stdout = io::stdout();
        // Start from a blank screen even where the alternate screen isn't
        // cleared on entry, so first-run setup text can't show through.
        // Cleared here rather than with `Terminal::clear`, which (since
        // ratatui 0.30) asks the terminal for its cursor position and fails
        // startup outright on one that doesn't answer.
        execute!(
            stdout,
            EnterAlternateScreen,
            // A paste arrives as one `Event::Paste`, not as keystrokes: its
            // newlines would otherwise send each line as a message, and its
            // letters would answer an open approval prompt.
            EnableBracketedPaste,
            // "Alternate scroll": the mouse wheel sends ↑/↓ on this screen,
            // which scroll the transcript — without capturing the mouse,
            // so selecting and copying text still works. Ignored by
            // terminals that don't know it.
            crossterm::style::Print("\x1b[?1007h"),
            crossterm::terminal::Clear(crossterm::terminal::ClearType::All),
            crossterm::cursor::MoveTo(0, 0)
        )?;
        let terminal = Terminal::new(CrosstermBackend::new(stdout))?;
        guard_panics(|| {
            let _ = restore_terminal();
        });
        Ok(Self { terminal })
    }

    pub fn terminal(&mut self) -> &mut Terminal<CrosstermBackend<Stdout>> {
        &mut self.terminal
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = restore_terminal();
    }
}

fn restore_terminal() -> io::Result<()> {
    // Both steps are attempted independently — a failure in one must not
    // skip the other, since they restore unrelated pieces of terminal
    // state (raw mode vs. the alternate screen buffer).
    let raw_mode_result = disable_raw_mode();
    let alt_screen_result = execute!(
        io::stdout(),
        crossterm::style::Print("\x1b[?1007l"),
        DisableBracketedPaste,
        LeaveAlternateScreen
    );
    raw_mode_result?;
    alt_screen_result?;
    Ok(())
}

static BACKGROUND_PANICS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// What background threads said when they panicked, oldest first: for
/// after the interface has closed.
pub fn take_background_panics() -> Vec<String> {
    std::mem::take(&mut *BACKGROUND_PANICS.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Installs the panic hook, with `restore` to give the terminal back. Only
/// a panic on the calling thread, which draws the interface, does that:
/// tokio catches one in a task, and the interface goes on. Restoring the
/// terminal under it would leave it drawing over the shell, with every key
/// echoed.
pub fn guard_panics(restore: impl Fn() + Send + Sync + 'static) {
    let interface = std::thread::current().id();
    let original_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        if std::thread::current().id() == interface {
            restore();
            original_hook(panic_info);
        } else {
            let mut panics = BACKGROUND_PANICS.lock().unwrap_or_else(PoisonError::into_inner);
            panics.push(panic_info.to_string());
        }
    }));
}
