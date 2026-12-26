//! Pure Elm-style state machine for `bak ui`.
//!
//! Contains zero `clap`, `ratatui`, `crossterm`, filesystem, or clock dependencies.

use std::fmt;

use zeroize::Zeroizing;

use crate::ops::{
    DiffOutcome, DoctorOutcome, RestoreFileOutcome, RestoreOutcome, RestorePhaseOutcome,
    SnapshotSummaryOutcome, StatusOutcome,
};

const PAGE_STEP: usize = 10;

/// Active screen rendered by `bak ui`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum View {
    /// Scrollable snapshot timeline.
    Timeline,
    /// Redacted unified diff viewer (snapshot vs live).
    Diff,
    /// Modal restore preview with explicit confirmation dialog.
    RestoreConfirm,
    /// Read-only doctor checks and exclusion summary.
    Doctor,
}

/// Terminal-agnostic navigation and command keys handled by [`update`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyInput {
    /// Move selection or scroll down one row/line.
    Down,
    /// Move selection or scroll up one row/line.
    Up,
    /// Scroll down one page.
    PageDown,
    /// Scroll up one page.
    PageUp,
    /// Open diff for the selected snapshot.
    Enter,
    /// Navigate back or dismiss the current view/dialog.
    Back,
    /// Toggle between Timeline and Doctor views.
    Tab,
    /// Request a dry-run restore preview for the active snapshot.
    Restore,
    /// Confirm a pending restore preview (`y` only inside [`View::RestoreConfirm`]).
    Confirm,
    /// Cancel a pending restore preview (`n`).
    Cancel,
    /// Refresh status, snapshot list, and doctor checks.
    Refresh,
    /// Exit `bak ui` without applying pending restores.
    Quit,
}

/// Events fed into the pure [`update`] transition function.
#[derive(Debug)]
pub(crate) enum Action {
    /// User pressed a mapped key.
    Key(KeyInput),
    /// Initial or refreshed data loaded via `ops::*`.
    DataLoaded {
        /// Repository status summary.
        status: StatusOutcome,
        /// Newest-first snapshot summaries.
        snapshots: Vec<SnapshotSummaryOutcome>,
        /// Read-only doctor check results.
        doctor: DoctorOutcome,
    },
    /// Redacted diff payload loaded for a snapshot.
    DiffLoaded(DiffOutcome),
    /// Dry-run restore preview loaded with one-time confirmation token.
    RestorePreviewLoaded {
        /// Target snapshot ID passed to the preview use case.
        snapshot_id: String,
        /// Dry-run preview outcome.
        preview: RestoreOutcome,
    },
    /// Confirmed restore finished applying.
    RestoreApplied(RestoreOutcome),
    /// Error feedback banner message (must already be redacted).
    ErrorMessage(String),
}

/// Side-effect requested by [`update`] and executed by the outer TUI runner.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Effect {
    /// No side effect required.
    None,
    /// Reload status, snapshots, and doctor checks.
    LoadAll,
    /// Load redacted diff between `snapshot_id` and live config.
    LoadDiff {
        /// Snapshot ID to compare against live config.
        snapshot_id: String,
    },
    /// Request a read-only restore preview and mint a one-time confirm token.
    PreviewRestore {
        /// Snapshot ID to preview restoring.
        snapshot_id: String,
    },
    /// Apply a previously previewed restore using its one-time token.
    ApplyRestore {
        /// Target snapshot ID.
        snapshot_id: String,
        /// Redacted one-time confirmation token.
        confirm_token: Zeroizing<String>,
    },
    /// Exit the TUI loop cleanly.
    Quit,
}

/// Non-fatal or error message displayed in the header banner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BannerMessage {
    /// True when rendering an error notice.
    pub(crate) is_error: bool,
    /// Redacted user-facing message text.
    pub(crate) text: String,
}

/// Modal state holding a pending dry-run restore confirmation token.
pub(crate) struct ConfirmDialog {
    /// Target snapshot ID to restore.
    pub(crate) snapshot_id: String,
    /// One-time confirmation token (zeroized on drop; masked in `Debug`).
    pub(crate) confirm_token: Zeroizing<String>,
    /// UTC expiry timestamp reported by the preview use case.
    pub(crate) expires_at: Option<String>,
    /// Planned per-file restore actions.
    pub(crate) files: Vec<RestoreFileOutcome>,
    /// Number of credential-flagged entries skipped by policy.
    pub(crate) skipped_credential_count: u64,
    /// Non-fatal preview warnings.
    pub(crate) warnings: Vec<String>,
    /// Scroll offset into `files`.
    pub(crate) scroll: usize,
    /// View to return to on cancel.
    pub(crate) return_view: View,
}

impl fmt::Debug for ConfirmDialog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfirmDialog")
            .field("snapshot_id", &self.snapshot_id)
            .field("confirm_token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .field("files", &self.files)
            .field("skipped_credential_count", &self.skipped_credential_count)
            .field("warnings", &self.warnings)
            .field("scroll", &self.scroll)
            .field("return_view", &self.return_view)
            .finish()
    }
}

impl ConfirmDialog {
    /// Returns a short non-secret prefix of the confirmation token for display.
    #[must_use]
    pub(crate) fn token_preview(&self) -> String {
        let prefix: String = self.confirm_token.chars().take(12).collect();
        if self.confirm_token.chars().count() > 12 {
            format!("{prefix}...")
        } else {
            prefix
        }
    }
}

/// Complete state of the interactive `bak ui` application.
#[derive(Debug)]
pub(crate) struct AppState {
    /// Active screen.
    pub(crate) view: View,
    /// Latest repository status summary.
    pub(crate) status: Option<StatusOutcome>,
    /// Newest-first snapshots shown in the timeline.
    pub(crate) snapshots: Vec<SnapshotSummaryOutcome>,
    /// Selected row index in `snapshots`.
    pub(crate) selected: usize,
    /// Loaded redacted diff outcome.
    pub(crate) diff: Option<DiffOutcome>,
    /// Snapshot ID associated with the currently loaded diff.
    pub(crate) diff_snapshot_id: Option<String>,
    /// Vertical line scroll offset inside the diff view.
    pub(crate) diff_scroll: usize,
    /// Pending restore confirmation dialog, present iff in [`View::RestoreConfirm`].
    pub(crate) confirm: Option<ConfirmDialog>,
    /// Loaded read-only doctor check outcome.
    pub(crate) doctor: Option<DoctorOutcome>,
    /// Vertical scroll offset inside the doctor view.
    pub(crate) doctor_scroll: usize,
    /// Optional status or error banner message.
    pub(crate) message: Option<BannerMessage>,
    /// Set to `true` once the user requests exit.
    pub(crate) should_quit: bool,
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

impl AppState {
    /// Creates an empty initial state anchored on [`View::Timeline`].
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self {
            view: View::Timeline,
            status: None,
            snapshots: Vec::new(),
            selected: 0,
            diff: None,
            diff_snapshot_id: None,
            diff_scroll: 0,
            confirm: None,
            doctor: None,
            doctor_scroll: 0,
            message: None,
            should_quit: false,
        }
    }

    /// Returns the currently selected snapshot summary, if any.
    #[must_use]
    pub(crate) fn selected_snapshot(&self) -> Option<&SnapshotSummaryOutcome> {
        self.snapshots.get(self.selected)
    }
}

/// Applies `action` to `state` and returns the next state plus any [`Effect`].
#[must_use]
pub(crate) fn update(mut state: AppState, action: Action) -> (AppState, Effect) {
    match action {
        Action::Key(key) => handle_key(state, key),
        Action::DataLoaded {
            status,
            snapshots,
            doctor,
        } => {
            state.status = Some(status);
            state.snapshots = snapshots;
            let max_idx = state.snapshots.len().saturating_sub(1);
            if state.selected > max_idx {
                state.selected = max_idx;
            }
            state.doctor = Some(doctor);
            (state, Effect::None)
        }
        Action::DiffLoaded(diff) => {
            state.diff_snapshot_id.clone_from(&diff.from);
            state.diff = Some(diff);
            state.diff_scroll = 0;
            state.view = View::Diff;
            state.message = None;
            (state, Effect::None)
        }
        Action::RestorePreviewLoaded {
            snapshot_id,
            preview,
        } => {
            if preview.phase != RestorePhaseOutcome::Preview {
                state.message = Some(BannerMessage {
                    is_error: true,
                    text: "restore preview returned an unexpected phase".to_owned(),
                });
                return (state, Effect::None);
            }
            let Some(token) = preview.confirm_token else {
                state.message = Some(BannerMessage {
                    is_error: true,
                    text: "restore preview did not return a confirmation token".to_owned(),
                });
                return (state, Effect::None);
            };
            state.confirm = Some(ConfirmDialog {
                snapshot_id,
                confirm_token: Zeroizing::new(token),
                expires_at: preview.expires_at,
                files: preview.files,
                skipped_credential_count: preview.skipped_credential_count,
                warnings: preview.warnings,
                scroll: 0,
                return_view: state.view,
            });
            state.view = View::RestoreConfirm;
            state.message = None;
            (state, Effect::None)
        }
        Action::RestoreApplied(outcome) => {
            let safety = outcome.safety_snapshot_id.as_deref().unwrap_or("none");
            state.confirm = None;
            state.view = View::Timeline;
            state.message = Some(BannerMessage {
                is_error: false,
                text: format!(
                    "restored {} file(s) from {} (safety snapshot: {safety})",
                    outcome.restored_count, outcome.target_snapshot_id
                ),
            });
            (state, Effect::LoadAll)
        }
        Action::ErrorMessage(text) => {
            state.message = Some(BannerMessage {
                is_error: true,
                text,
            });
            (state, Effect::None)
        }
    }
}

fn handle_key(mut state: AppState, key: KeyInput) -> (AppState, Effect) {
    if key == KeyInput::Quit {
        state.confirm = None;
        state.should_quit = true;
        return (state, Effect::Quit);
    }

    match state.view {
        View::Timeline => handle_timeline_key(state, key),
        View::Diff => handle_diff_key(state, key),
        View::RestoreConfirm => handle_confirm_key(state, key),
        View::Doctor => handle_doctor_key(state, key),
    }
}

fn handle_timeline_key(mut state: AppState, key: KeyInput) -> (AppState, Effect) {
    let max_idx = state.snapshots.len().saturating_sub(1);
    match key {
        KeyInput::Down => {
            state.selected = state.selected.saturating_add(1).min(max_idx);
            (state, Effect::None)
        }
        KeyInput::Up => {
            state.selected = state.selected.saturating_sub(1);
            (state, Effect::None)
        }
        KeyInput::PageDown => {
            state.selected = state.selected.saturating_add(PAGE_STEP).min(max_idx);
            (state, Effect::None)
        }
        KeyInput::PageUp => {
            state.selected = state.selected.saturating_sub(PAGE_STEP);
            (state, Effect::None)
        }
        KeyInput::Enter => {
            let effect = state
                .selected_snapshot()
                .map_or(Effect::None, |snap| Effect::LoadDiff {
                    snapshot_id: snap.id.clone(),
                });
            (state, effect)
        }
        KeyInput::Restore => {
            let effect =
                state
                    .selected_snapshot()
                    .map_or(Effect::None, |snap| Effect::PreviewRestore {
                        snapshot_id: snap.id.clone(),
                    });
            (state, effect)
        }
        KeyInput::Tab => {
            state.view = View::Doctor;
            state.doctor_scroll = 0;
            (state, Effect::None)
        }
        KeyInput::Refresh => (state, Effect::LoadAll),
        KeyInput::Back | KeyInput::Confirm | KeyInput::Cancel | KeyInput::Quit => {
            (state, Effect::None)
        }
    }
}

fn handle_diff_key(mut state: AppState, key: KeyInput) -> (AppState, Effect) {
    match key {
        KeyInput::Down => {
            state.diff_scroll = state.diff_scroll.saturating_add(1);
            (state, Effect::None)
        }
        KeyInput::Up => {
            state.diff_scroll = state.diff_scroll.saturating_sub(1);
            (state, Effect::None)
        }
        KeyInput::PageDown => {
            state.diff_scroll = state.diff_scroll.saturating_add(PAGE_STEP);
            (state, Effect::None)
        }
        KeyInput::PageUp => {
            state.diff_scroll = state.diff_scroll.saturating_sub(PAGE_STEP);
            (state, Effect::None)
        }
        KeyInput::Restore => {
            let effect = state
                .diff_snapshot_id
                .as_ref()
                .filter(|id| id.as_str() != "live")
                .map_or(Effect::None, |id| Effect::PreviewRestore {
                    snapshot_id: id.clone(),
                });
            (state, effect)
        }
        KeyInput::Tab => {
            state.view = View::Doctor;
            state.doctor_scroll = 0;
            (state, Effect::None)
        }
        KeyInput::Back => {
            state.view = View::Timeline;
            (state, Effect::None)
        }
        KeyInput::Enter
        | KeyInput::Confirm
        | KeyInput::Cancel
        | KeyInput::Refresh
        | KeyInput::Quit => (state, Effect::None),
    }
}

fn handle_confirm_key(mut state: AppState, key: KeyInput) -> (AppState, Effect) {
    match key {
        KeyInput::Down => {
            if let Some(ref mut dialog) = state.confirm {
                let max_scroll = dialog.files.len().saturating_sub(1);
                dialog.scroll = dialog.scroll.saturating_add(1).min(max_scroll);
            }
            (state, Effect::None)
        }
        KeyInput::Up => {
            if let Some(ref mut dialog) = state.confirm {
                dialog.scroll = dialog.scroll.saturating_sub(1);
            }
            (state, Effect::None)
        }
        KeyInput::PageDown => {
            if let Some(ref mut dialog) = state.confirm {
                let max_scroll = dialog.files.len().saturating_sub(1);
                dialog.scroll = dialog.scroll.saturating_add(PAGE_STEP).min(max_scroll);
            }
            (state, Effect::None)
        }
        KeyInput::PageUp => {
            if let Some(ref mut dialog) = state.confirm {
                dialog.scroll = dialog.scroll.saturating_sub(PAGE_STEP);
            }
            (state, Effect::None)
        }
        KeyInput::Confirm => {
            if let Some(dialog) = state.confirm.take() {
                state.view = View::Timeline;
                return (
                    state,
                    Effect::ApplyRestore {
                        snapshot_id: dialog.snapshot_id,
                        confirm_token: dialog.confirm_token,
                    },
                );
            }
            state.view = View::Timeline;
            (state, Effect::None)
        }
        KeyInput::Cancel | KeyInput::Back => {
            let return_view = state
                .confirm
                .take()
                .map_or(View::Timeline, |dialog| dialog.return_view);
            state.view = return_view;
            state.message = Some(BannerMessage {
                is_error: false,
                text: "restore cancelled".to_owned(),
            });
            (state, Effect::None)
        }
        KeyInput::Tab
        | KeyInput::Restore
        | KeyInput::Enter
        | KeyInput::Refresh
        | KeyInput::Quit => (state, Effect::None),
    }
}

fn handle_doctor_key(mut state: AppState, key: KeyInput) -> (AppState, Effect) {
    match key {
        KeyInput::Down => {
            state.doctor_scroll = state.doctor_scroll.saturating_add(1);
            (state, Effect::None)
        }
        KeyInput::Up => {
            state.doctor_scroll = state.doctor_scroll.saturating_sub(1);
            (state, Effect::None)
        }
        KeyInput::PageDown => {
            state.doctor_scroll = state.doctor_scroll.saturating_add(PAGE_STEP);
            (state, Effect::None)
        }
        KeyInput::PageUp => {
            state.doctor_scroll = state.doctor_scroll.saturating_sub(PAGE_STEP);
            (state, Effect::None)
        }
        KeyInput::Tab | KeyInput::Back => {
            state.view = View::Timeline;
            (state, Effect::None)
        }
        KeyInput::Refresh => (state, Effect::LoadAll),
        KeyInput::Enter
        | KeyInput::Restore
        | KeyInput::Confirm
        | KeyInput::Cancel
        | KeyInput::Quit => (state, Effect::None),
    }
}
