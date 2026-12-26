//! Pure `ratatui` renderer for `bak ui` (zero I/O, zero `crossterm`).

use bak_core::SnapshotReason;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};

use crate::ops::{
    DiffOutcome, DiffStatusOutcome, DoctorCheckStatusOutcome, DoctorOutcome, RestoreActionOutcome,
    StatusStateOutcome,
};
use crate::tui::app::{AppState, ConfirmDialog, View};
use crate::wire::CLI_REDACTED_MARKER;

/// Renders the entire `bak ui` frame for `state`.
pub(crate) fn render(frame: &mut Frame<'_>, state: &AppState) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }

    let banner_height = u16::from(state.message.is_some());
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(banner_height),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(area);

    render_header(frame, chunks[0], state);
    if let Some(ref banner) = state.message {
        let style = if banner.is_error {
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Yellow)
        };
        let line = Line::from(Span::styled(banner.text.clone(), style));
        frame.render_widget(Paragraph::new(line), chunks[1]);
    }

    match state.view {
        View::Timeline => render_timeline(frame, chunks[2], state),
        View::Diff => render_diff(frame, chunks[2], state),
        View::RestoreConfirm => render_restore_confirm(frame, chunks[2], state),
        View::Doctor => render_doctor(frame, chunks[2], state),
    }

    render_footer(frame, chunks[3], state.view);
}

fn render_header(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let (repo_label, repo_color) = match state.status.as_ref().map(|s| s.state) {
        Some(StatusStateOutcome::Clean) => ("clean", Color::Green),
        Some(StatusStateOutcome::Drifted) => ("drifted", Color::Yellow),
        Some(StatusStateOutcome::Uninitialized) => ("uninitialized", Color::DarkGray),
        Some(StatusStateOutcome::Degraded) => ("degraded", Color::Red),
        None => ("loading", Color::DarkGray),
    };

    let (creds_label, creds_color) = if state
        .status
        .as_ref()
        .is_some_and(|s| s.security.include_credentials)
    {
        ("creds:INCLUDED", Color::Yellow)
    } else {
        ("creds:off", Color::DarkGray)
    };

    let tab_style = |active: bool| {
        if active {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else {
            Style::default().fg(Color::DarkGray)
        }
    };

    let spans = vec![
        Span::styled("bak ui ", Style::default().add_modifier(Modifier::BOLD)),
        Span::styled(format!("[{repo_label}]"), Style::default().fg(repo_color)),
        Span::raw(" "),
        Span::styled(creds_label, Style::default().fg(creds_color)),
        Span::raw("  "),
        Span::styled("Timeline", tab_style(state.view == View::Timeline)),
        Span::raw(" | "),
        Span::styled("Doctor", tab_style(state.view == View::Doctor)),
    ];
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_timeline(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let block = Block::default().borders(Borders::ALL).title("Snapshots");
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if state.snapshots.is_empty() {
        let empty =
            Paragraph::new("No snapshots yet. Run `bak snap` to create your first snapshot.")
                .style(Style::default().fg(Color::DarkGray))
                .wrap(Wrap { trim: true });
        frame.render_widget(empty, inner);
        return;
    }

    let visible = usize::from(inner.height.max(1));
    let start = if state.selected >= visible {
        state.selected + 1 - visible
    } else {
        0
    };

    let lines: Vec<Line<'static>> = state
        .snapshots
        .iter()
        .enumerate()
        .skip(start)
        .take(visible)
        .map(|(idx, snap)| {
            let selected = idx == state.selected;
            let prefix = if selected { "> " } else { "  " };
            let reason = reason_label(snap.reason);
            let agents = if snap.agents.is_empty() {
                "-".to_owned()
            } else {
                snap.agents.join(",")
            };
            let label = snap.label.as_deref().unwrap_or("-");
            let creds = if snap.contains_credentials {
                " [creds]"
            } else {
                ""
            };
            let row = format!(
                "{prefix}{}  {}  {}  {}f  [{agents}]  {label}{creds}",
                snap.id, snap.created_at, reason, snap.file_count
            );
            let style = if selected {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else {
                Style::default()
            };
            Line::from(Span::styled(row, style))
        })
        .collect();

    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_diff(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let title = state.diff.as_ref().map_or_else(
        || "Diff".to_owned(),
        |d| {
            let from = d.from.as_deref().unwrap_or("empty");
            let trunc = if d.truncated { " [truncated]" } else { "" };
            format!("Diff {from} -> {}{trunc}", d.to)
        },
    );
    let block = Block::default().borders(Borders::ALL).title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(ref diff) = state.diff else {
        frame.render_widget(
            Paragraph::new("No diff loaded.").style(Style::default().fg(Color::DarkGray)),
            inner,
        );
        return;
    };

    let lines = build_diff_lines(diff);
    let max_scroll = lines.len().saturating_sub(usize::from(inner.height.max(1)));
    let scroll = state.diff_scroll.min(max_scroll);
    let visible: Vec<Line<'static>> = lines
        .into_iter()
        .skip(scroll)
        .take(usize::from(inner.height.max(1)))
        .collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn build_diff_lines(diff: &DiffOutcome) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let redacted_count = diff.files.iter().filter(|f| f.redacted).count();
    if redacted_count > 0 {
        lines.push(Line::from(Span::styled(
            format!(
                "Security notice: {redacted_count} credential-flagged file(s) redacted in TUI view."
            ),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )));
    }
    if diff.files.is_empty() {
        lines.push(Line::from(Span::styled(
            "No differences between selected snapshot and live config.",
            Style::default().fg(Color::Green),
        )));
        return lines;
    }

    for file in &diff.files {
        let status = match file.status {
            DiffStatusOutcome::Added => "added",
            DiffStatusOutcome::Removed => "removed",
            DiffStatusOutcome::Modified => "modified",
            DiffStatusOutcome::TypeChanged => "type-changed",
            DiffStatusOutcome::SkippedCredential => "skipped-credential",
            DiffStatusOutcome::Unchanged => "unchanged",
        };
        lines.push(Line::from(Span::styled(
            format!("=== {} ({status}) ===", file.path),
            Style::default().add_modifier(Modifier::BOLD),
        )));

        // Never inspect or render `file.hunk` when `file.redacted` is true.
        if file.redacted {
            lines.push(Line::from(Span::styled(
                format!("  {CLI_REDACTED_MARKER}"),
                Style::default().fg(Color::Yellow),
            )));
            continue;
        }

        if file.binary {
            lines.push(Line::from(Span::styled(
                "  [binary file]",
                Style::default().fg(Color::DarkGray),
            )));
            continue;
        }

        if let Some(ref hunk) = file.hunk {
            for raw in hunk.lines() {
                let style = if raw.starts_with("@@") {
                    Style::default().fg(Color::Cyan)
                } else if raw.starts_with('+') {
                    Style::default().fg(Color::Green)
                } else if raw.starts_with('-') {
                    Style::default().fg(Color::Red)
                } else {
                    Style::default()
                };
                lines.push(Line::from(Span::styled(raw.to_owned(), style)));
            }
        }
    }
    lines
}

fn render_restore_confirm(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title("Confirm Restore")
        .border_style(Style::default().fg(Color::Yellow));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(ref dialog) = state.confirm else {
        frame.render_widget(Paragraph::new("No restore preview active."), inner);
        return;
    };

    let lines = build_confirm_lines(dialog);
    let visible = usize::from(inner.height.max(1));
    let max_scroll = lines.len().saturating_sub(visible);
    let scroll = dialog.scroll.min(max_scroll);
    let slice: Vec<Line<'static>> = lines.into_iter().skip(scroll).take(visible).collect();
    frame.render_widget(Paragraph::new(slice).wrap(Wrap { trim: false }), inner);
}

fn build_confirm_lines(dialog: &ConfirmDialog) -> Vec<Line<'static>> {
    let expires = dialog.expires_at.as_deref().unwrap_or("unknown");
    let mut lines = vec![
        Line::from(vec![
            Span::styled(
                "Target snapshot: ",
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::styled(dialog.snapshot_id.clone(), Style::default().fg(Color::Cyan)),
        ]),
        Line::from(format!(
            "Token: {}  (expires: {expires})",
            dialog.token_preview()
        )),
        Line::from(Span::styled(
            "A pre-restore safety snapshot will be created before applying.",
            Style::default().fg(Color::Green),
        )),
    ];

    if dialog.skipped_credential_count > 0 {
        lines.push(Line::from(Span::styled(
            format!(
                "Skipped credential files: {}",
                dialog.skipped_credential_count
            ),
            Style::default().fg(Color::Yellow),
        )));
    }
    for warning in &dialog.warnings {
        lines.push(Line::from(Span::styled(
            format!("warning: {warning}"),
            Style::default().fg(Color::Yellow),
        )));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        format!("Planned actions ({}):", dialog.files.len()),
        Style::default().add_modifier(Modifier::BOLD),
    )));
    for file in &dialog.files {
        let (tag, color) = match file.action {
            RestoreActionOutcome::Restore => ("restore", Color::Yellow),
            RestoreActionOutcome::Create => ("create", Color::Green),
            RestoreActionOutcome::Delete => ("delete", Color::Red),
            RestoreActionOutcome::SkipCredential => ("skip-cred", Color::DarkGray),
            RestoreActionOutcome::Unchanged => ("unchanged", Color::DarkGray),
        };
        lines.push(Line::from(vec![
            Span::styled(format!("  [{tag}] "), Style::default().fg(color)),
            Span::raw(file.path.clone()),
        ]));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Press y to confirm restore | Esc or n to cancel",
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    )));
    lines
}

fn render_doctor(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let title = state.doctor.as_ref().map_or_else(
        || "Doctor".to_owned(),
        |doc| {
            let label = if doc.healthy {
                "healthy"
            } else {
                "attention needed"
            };
            format!("Doctor ({label})")
        },
    );
    let block = Block::default().borders(Borders::ALL).title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(ref doctor) = state.doctor else {
        frame.render_widget(
            Paragraph::new("Doctor checks not loaded.").style(Style::default().fg(Color::DarkGray)),
            inner,
        );
        return;
    };

    let lines = build_doctor_lines(doctor);
    let visible = usize::from(inner.height.max(1));
    let max_scroll = lines.len().saturating_sub(visible);
    let scroll = state.doctor_scroll.min(max_scroll);
    let slice: Vec<Line<'static>> = lines.into_iter().skip(scroll).take(visible).collect();
    frame.render_widget(Paragraph::new(slice).wrap(Wrap { trim: false }), inner);
}

fn build_doctor_lines(doctor: &DoctorOutcome) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for check in &doctor.checks {
        let (badge, color) = match check.status {
            DoctorCheckStatusOutcome::Pass => ("PASS", Color::Green),
            DoctorCheckStatusOutcome::Warn => ("WARN", Color::Yellow),
            DoctorCheckStatusOutcome::Fail => ("FAIL", Color::Red),
            DoctorCheckStatusOutcome::Skip => ("SKIP", Color::DarkGray),
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!("[{badge}] "),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                check.id.clone(),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(" - {}", check.message)),
        ]));
        if let Some(ref hint) = check.hint {
            lines.push(Line::from(Span::styled(
                format!("       hint: {hint}"),
                Style::default().fg(Color::DarkGray),
            )));
        }
    }

    lines.push(Line::from(""));
    if doctor.v1_detected_read_only {
        lines.push(Line::from(Span::styled(
            "legacy v1 config detected (read-only; never mutated)",
            Style::default().fg(Color::Yellow),
        )));
    }
    lines.push(Line::from(format!(
        "omarchy exclusions: detected={} skipped_symlinks={} account_store_excluded={}",
        doctor.omarchy_exclusions.detected,
        doctor.omarchy_exclusions.skipped_symlink_count,
        doctor.omarchy_exclusions.account_store_excluded
    )));
    if !doctor.broken_symlinks.is_empty() {
        lines.push(Line::from(format!(
            "broken symlinks ({}):",
            doctor.broken_symlinks.len()
        )));
        for broken in &doctor.broken_symlinks {
            lines.push(Line::from(format!(
                "  - {} ({})",
                broken.path, broken.reason
            )));
        }
    }
    lines
}

fn render_footer(frame: &mut Frame<'_>, area: Rect, view: View) {
    let narrow = area.width < 60;
    let text = match (view, narrow) {
        (View::Timeline, true) => "j/k | Enter diff | r | Tab | q quit",
        (View::Timeline, false) => {
            "j/k move | Enter diff | r restore | Tab doctor | g refresh | q quit"
        }
        (View::Diff, true) => "j/k | r restore | Esc back | q quit",
        (View::Diff, false) => "j/k scroll | r restore | Tab doctor | Esc back | q quit",
        (View::RestoreConfirm, true) => "j/k | y confirm | Esc cancel | q quit",
        (View::RestoreConfirm, false) => "j/k scroll | y confirm | Esc/n cancel | q quit",
        (View::Doctor, true) => "j/k | Tab back | g refresh | q quit",
        (View::Doctor, false) => "j/k scroll | g refresh | Tab timeline | q quit",
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            text,
            Style::default().fg(Color::DarkGray),
        ))),
        area,
    );
}

const fn reason_label(reason: SnapshotReason) -> &'static str {
    match reason {
        SnapshotReason::Manual => "manual",
        SnapshotReason::Scheduled => "scheduled",
        SnapshotReason::Hook => "hook",
        SnapshotReason::PreRestore => "pre-restore",
        SnapshotReason::PreExport => "pre-export",
    }
}
