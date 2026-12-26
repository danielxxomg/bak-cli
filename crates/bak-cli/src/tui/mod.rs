//! Optional interactive terminal UI (`bak ui`), gated behind `--features ui`.
//!
//! All CAS reads, diffs, previews, restores, and doctor checks delegate directly
//! to `crate::ops::*`. Diffs always run with `show_secrets = false`.

mod app;
mod render;
#[cfg(test)]
mod tests;

use std::io::{self, IsTerminal};

use crossterm::cursor::Show;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use self::app::{Action, AppState, Effect, KeyInput, update};
use crate::app::AppContext;
use crate::ops::{
    self, DiffInput, DiffTargetInput, ListInput, MAX_DIFF_LINES, MAX_LIST_LIMIT,
    RestoreConfirmInput, RestorePreviewInput,
};
use crate::wire::{CliError, ErrorCode};

/// RAII terminal mode guard restoring alternate screen, cursor, and raw mode on drop.
struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self, CliError> {
        enable_raw_mode().map_err(|err| io_tui_err("enable raw mode", err.kind()))?;
        if let Err(err) = execute!(io::stdout(), EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(io_tui_err("enter alternate screen", err.kind()));
        }
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        let _ = execute!(stdout, LeaveAlternateScreen, Show);
        let _ = disable_raw_mode();
    }
}

/// Runs the interactive `bak ui` terminal application.
///
/// # Errors
///
/// Returns [`CliError`] when stdin/stdout are not interactive terminals or when
/// terminal setup/rendering fails.
pub(crate) fn run_tui(ctx: &AppContext) -> Result<(), CliError> {
    ensure_interactive_tty(io::stdin().is_terminal(), io::stdout().is_terminal())?;

    let _guard = TerminalGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)
        .map_err(|err| io_tui_err("initialize terminal backend", err.kind()))?;

    let (mut state, _) = update(
        AppState::new(),
        load_all_action(ctx, AppContext::now_unix()),
    );

    loop {
        terminal
            .draw(|frame| render::render(frame, &state))
            .map_err(|err| io_tui_err("draw frame", err.kind()))?;

        if state.should_quit {
            break;
        }

        let ev = event::read().map_err(|err| io_tui_err("read terminal event", err.kind()))?;
        let Event::Key(key) = ev else {
            continue;
        };
        let Some(mapped) = map_key_event(key) else {
            continue;
        };

        let (next, effect) = update(state, Action::Key(mapped));
        state = execute_effect(ctx, next, effect);
        if state.should_quit {
            break;
        }
    }

    Ok(())
}

fn map_key_event(key: KeyEvent) -> Option<KeyInput> {
    if key.kind != KeyEventKind::Press {
        return None;
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c')) {
        return Some(KeyInput::Quit);
    }
    match key.code {
        KeyCode::Down | KeyCode::Char('j') => Some(KeyInput::Down),
        KeyCode::Up | KeyCode::Char('k') => Some(KeyInput::Up),
        KeyCode::PageDown => Some(KeyInput::PageDown),
        KeyCode::PageUp => Some(KeyInput::PageUp),
        KeyCode::Enter => Some(KeyInput::Enter),
        KeyCode::Esc | KeyCode::Backspace | KeyCode::Char('h') => Some(KeyInput::Back),
        KeyCode::Tab => Some(KeyInput::Tab),
        KeyCode::Char('r') => Some(KeyInput::Restore),
        KeyCode::Char('y') => Some(KeyInput::Confirm),
        KeyCode::Char('n') => Some(KeyInput::Cancel),
        KeyCode::Char('g') => Some(KeyInput::Refresh),
        KeyCode::Char('q') => Some(KeyInput::Quit),
        _ => None,
    }
}

fn execute_effect(ctx: &AppContext, mut state: AppState, mut effect: Effect) -> AppState {
    // Cap chained follow-up effects (e.g., RestoreApplied -> LoadAll) to avoid runaway loops.
    for _ in 0..4 {
        let now_unix = AppContext::now_unix();
        let action = match effect {
            Effect::None | Effect::Quit => break,
            Effect::LoadAll => load_all_action(ctx, now_unix),
            Effect::LoadDiff { snapshot_id } => load_diff_action(ctx, snapshot_id),
            Effect::PreviewRestore { snapshot_id } => {
                preview_restore_action(ctx, snapshot_id, now_unix)
            }
            Effect::ApplyRestore {
                snapshot_id,
                confirm_token,
            } => apply_restore_action(ctx, snapshot_id, &confirm_token, now_unix),
        };
        let (next_state, next_effect) = update(state, action);
        state = next_state;
        effect = next_effect;
    }
    state
}

fn load_all_action(ctx: &AppContext, now_unix: i64) -> Action {
    let status = match ops::use_case_status(ctx, now_unix) {
        Ok(out) => out.data,
        Err(err) => return Action::ErrorMessage(format_cli_error(&err)),
    };
    let list = match ops::use_case_list(
        ctx,
        &ListInput {
            limit: MAX_LIST_LIMIT,
            cursor: None,
            agent: None,
        },
    ) {
        Ok(out) => out.data,
        Err(err) => return Action::ErrorMessage(format_cli_error(&err)),
    };
    let doctor = ops::use_case_doctor(ctx, now_unix).data;
    Action::DataLoaded {
        status,
        snapshots: list.snapshots,
        doctor,
    }
}

pub(crate) fn load_diff_action(ctx: &AppContext, snapshot_id: String) -> Action {
    let input = DiffInput {
        from: Some(DiffTargetInput::Snapshot(snapshot_id)),
        to: DiffTargetInput::Live,
        path: None,
        stat_only: false,
        max_lines: MAX_DIFF_LINES,
        // TUI diff view always redacts credentials unconditionally.
        show_secrets: false,
        interactive_tty: false,
    };
    match ops::use_case_diff(ctx, &input) {
        Ok(out) => Action::DiffLoaded(out.data),
        Err(err) => Action::ErrorMessage(format_cli_error(&err)),
    }
}

fn preview_restore_action(ctx: &AppContext, snapshot_id: String, now_unix: i64) -> Action {
    let input = RestorePreviewInput {
        snapshot_id: Some(snapshot_id.clone()),
        paths: Vec::new(),
    };
    match ops::use_case_restore_dry_run(ctx, &input, now_unix) {
        Ok(out) => Action::RestorePreviewLoaded {
            snapshot_id,
            preview: out.data,
        },
        Err(err) => Action::ErrorMessage(format_cli_error(&err)),
    }
}

fn apply_restore_action(
    ctx: &AppContext,
    snapshot_id: String,
    confirm_token: &str,
    now_unix: i64,
) -> Action {
    let input = RestoreConfirmInput {
        snapshot_id: Some(snapshot_id),
        paths: Vec::new(),
        confirm_token: confirm_token.to_owned(),
    };
    match ops::use_case_restore_confirm(ctx, &input, now_unix) {
        Ok(out) => Action::RestoreApplied(out.data),
        Err(err) => Action::ErrorMessage(format_cli_error(&err)),
    }
}

fn ensure_interactive_tty(stdin_is_tty: bool, stdout_is_tty: bool) -> Result<(), CliError> {
    if !stdin_is_tty || !stdout_is_tty {
        return Err(CliError::validation_with_hint(
            "ui: interactive terminal required",
            "run `bak ui` inside a TTY, or use `bak list`, `bak diff`, and `bak doctor`",
        ));
    }
    Ok(())
}

fn format_cli_error(err: &CliError) -> String {
    match err.hint {
        Some(ref hint) => format!("{} ({hint})", err.message),
        None => err.message.clone(),
    }
}

fn io_tui_err(op: &str, kind: io::ErrorKind) -> CliError {
    CliError::new(
        ErrorCode::IoError,
        format!("ui: {op} failed ({kind:?})"),
        false,
        None,
    )
}
