//! Human-readable stdout and stderr formatters for non-`--json` invocations.

use std::io::{self, Write};

use crate::wire::{
    ConfigData, DiffData, DoctorData, ExportData, HookInfoData, ImportData, InitData, ListData,
    RestoreData, ScheduleData, SnapData, StatusData, WireCheckStatus, WireDiffStatus,
    WireRestoreAction, WireRestorePhase, WireSchedulerBackend, WireStatusState,
};

/// Prints non-fatal warnings to stderr in human mode.
///
/// # Errors
///
/// Returns [`io::Error`] if writing to `stderr` fails.
pub(crate) fn write_warnings(stderr: &mut impl Write, warnings: &[String]) -> io::Result<()> {
    for warning in warnings {
        writeln!(stderr, "warning: {warning}")?;
    }
    Ok(())
}

/// Formats `bak status` for terminal output.
///
/// # Errors
///
/// Returns [`io::Error`] if writing fails.
pub(crate) fn write_status(out: &mut (impl Write + ?Sized), data: &StatusData) -> io::Result<()> {
    let state = match data.state {
        WireStatusState::Clean => "clean",
        WireStatusState::Drifted => "drifted",
        WireStatusState::Uninitialized => "uninitialized",
        WireStatusState::Degraded => "degraded",
    };
    writeln!(out, "state: {state}")?;
    writeln!(
        out,
        "tracked agents: {}",
        if data.tracked_agents.is_empty() {
            "none".to_owned()
        } else {
            data.tracked_agents.join(", ")
        }
    )?;
    writeln!(out, "drifted files: {}", data.drifted_count)?;
    if let Some(ref snap) = data.last_snapshot {
        writeln!(
            out,
            "last snapshot: {} ({}, {} files)",
            snap.id, snap.created_at, snap.file_count
        )?;
    } else {
        writeln!(out, "last snapshot: none")?;
    }
    let backend = backend_label(data.scheduler.backend);
    writeln!(
        out,
        "scheduler: installed={} backend={backend} stale={}",
        data.scheduler.installed, data.scheduler.stale
    )?;
    if data.security.include_credentials {
        let since = data
            .security
            .include_credentials_enabled_at
            .as_deref()
            .unwrap_or("unknown");
        writeln!(
            out,
            "credentials: INCLUDED (since {since}) [store {}]",
            data.security.store_mode
        )?;
    } else {
        writeln!(
            out,
            "credentials: excluded (default) [store {}]",
            data.security.store_mode
        )?;
    }
    Ok(())
}

/// Formats `bak snap` for terminal output.
///
/// # Errors
///
/// Returns [`io::Error`] if writing fails.
pub(crate) fn write_snap(out: &mut (impl Write + ?Sized), data: &SnapData) -> io::Result<()> {
    let id = data.snapshot_id.as_deref().unwrap_or("none");
    if data.created {
        writeln!(
            out,
            "created snapshot {id} (bytes={}, skipped={})",
            data.dedup_bytes, data.skipped_count
        )
    } else {
        writeln!(
            out,
            "no snapshot created (latest={id}, skipped={})",
            data.skipped_count
        )
    }
}

/// Formats `bak list` for terminal output.
///
/// # Errors
///
/// Returns [`io::Error`] if writing fails.
pub(crate) fn write_list(out: &mut (impl Write + ?Sized), data: &ListData) -> io::Result<()> {
    if data.snapshots.is_empty() {
        return writeln!(out, "no snapshots found");
    }
    for snap in &data.snapshots {
        let label = snap.label.as_deref().unwrap_or("-");
        let creds = if snap.contains_credentials {
            " creds"
        } else {
            ""
        };
        writeln!(
            out,
            "{}  {}  {} files  label={label}{creds}",
            snap.id, snap.created_at, snap.file_count
        )?;
    }
    if let Some(ref cursor) = data.next_cursor {
        writeln!(out, "next cursor: {cursor}")?;
    }
    Ok(())
}

/// Formats `bak diff` for terminal output.
///
/// # Errors
///
/// Returns [`io::Error`] if writing fails.
pub(crate) fn write_diff(out: &mut (impl Write + ?Sized), data: &DiffData) -> io::Result<()> {
    let from = data.from.as_deref().unwrap_or("none");
    writeln!(out, "diff {from} -> {}", data.to)?;
    if data.files.is_empty() {
        return writeln!(out, "no differences");
    }
    for file in &data.files {
        let status = match file.status {
            WireDiffStatus::Added => "added",
            WireDiffStatus::Removed => "removed",
            WireDiffStatus::Modified => "modified",
            WireDiffStatus::TypeChanged => "type_changed",
            WireDiffStatus::SkippedCredential => "skipped_credential",
            WireDiffStatus::Unchanged => "unchanged",
        };
        writeln!(
            out,
            "[{status}] {} (+{} -{})",
            file.path, file.lines_added, file.lines_removed
        )?;
        if !data.stat_only
            && let Some(ref hunk) = file.hunk
        {
            writeln!(out, "{hunk}")?;
        }
    }
    if data.truncated {
        writeln!(out, "(diff output truncated)")?;
    }
    Ok(())
}

/// Formats `bak restore` or `bak undo` for terminal output.
///
/// # Errors
///
/// Returns [`io::Error`] if writing fails.
pub(crate) fn write_restore(out: &mut (impl Write + ?Sized), data: &RestoreData) -> io::Result<()> {
    match data.phase {
        WireRestorePhase::Preview => {
            writeln!(out, "preview restore target: {}", data.target_snapshot_id)?;
            if let Some(ref token) = data.confirm_token {
                writeln!(out, "confirm token: {token}")?;
            }
            if let Some(ref expires) = data.expires_at {
                writeln!(out, "expires at: {expires}")?;
            }
        }
        WireRestorePhase::Applied => {
            writeln!(
                out,
                "restored {} entries from {}",
                data.restored_count, data.target_snapshot_id
            )?;
            if let Some(ref safety) = data.safety_snapshot_id {
                writeln!(out, "safety snapshot: {safety}")?;
            }
        }
    }
    for file in &data.files {
        let action = match file.action {
            WireRestoreAction::Restore => "restore",
            WireRestoreAction::Delete => "delete",
            WireRestoreAction::Create => "create",
            WireRestoreAction::SkipCredential => "skip_credential",
            WireRestoreAction::Unchanged => "unchanged",
        };
        writeln!(out, "  [{action}] {}", file.path)?;
    }
    Ok(())
}

/// Formats `bak doctor` for terminal output.
///
/// # Errors
///
/// Returns [`io::Error`] if writing fails.
pub(crate) fn write_doctor(out: &mut (impl Write + ?Sized), data: &DoctorData) -> io::Result<()> {
    writeln!(
        out,
        "healthy: {} (v1_detected_read_only={}, include_credentials={})",
        data.healthy, data.v1_detected_read_only, data.include_credentials
    )?;
    for check in &data.checks {
        let status = match check.status {
            WireCheckStatus::Pass => "PASS",
            WireCheckStatus::Warn => "WARN",
            WireCheckStatus::Fail => "FAIL",
            WireCheckStatus::Skip => "SKIP",
        };
        writeln!(out, "[{status}] {}: {}", check.id, check.message)?;
        if let Some(ref hint) = check.hint {
            writeln!(out, "       hint: {hint}")?;
        }
    }
    Ok(())
}

/// Formats `bak export` for terminal output.
///
/// # Errors
///
/// Returns [`io::Error`] if writing fails.
pub(crate) fn write_export(out: &mut (impl Write + ?Sized), data: &ExportData) -> io::Result<()> {
    writeln!(
        out,
        "export mode={} snapshot={} dry_run={} entries={} plaintext_bytes={} contains_credentials={}",
        data.mode,
        data.snapshot_id,
        data.dry_run,
        data.entry_count,
        data.plaintext_bytes,
        data.contains_credentials
    )
}

/// Formats `bak schedule` for terminal output.
///
/// # Errors
///
/// Returns [`io::Error`] if writing fails.
pub(crate) fn write_schedule(
    out: &mut (impl Write + ?Sized),
    data: &ScheduleData,
) -> io::Result<()> {
    writeln!(
        out,
        "schedule {}: profile={} backend={} installed={}",
        data.action,
        data.profile,
        backend_label(data.backend),
        data.installed
    )
}

/// Formats `bak hook install|status` for terminal output.
///
/// # Errors
///
/// Returns [`io::Error`] if writing fails.
pub(crate) fn write_hook_info(
    out: &mut (impl Write + ?Sized),
    data: &HookInfoData,
) -> io::Result<()> {
    writeln!(
        out,
        "hook {}: debounce={}s volatile_debounce={}s",
        data.action, data.debounce_seconds, data.volatile_debounce_seconds
    )?;
    for snippet in &data.snippets {
        writeln!(
            out,
            "\n--- {} ({}) ---\n{}",
            snippet.agent, snippet.target_path, snippet.snippet
        )?;
    }
    Ok(())
}

/// Formats `bak import` preview/applied output for terminals.
///
/// # Errors
///
/// Returns [`io::Error`] if writing fails.
pub(crate) fn write_import(out: &mut (impl Write + ?Sized), data: &ImportData) -> io::Result<()> {
    if let (Some(src), Some(dst)) = (&data.source_platform, &data.target_platform) {
        writeln!(out, "remap: {src} -> {dst}")?;
    }
    if let Some(ref agents) = data.filtered_agents {
        writeln!(out, "agents: {}", agents.join(", "))?;
    }
    match data.phase {
        WireRestorePhase::Preview => {
            writeln!(
                out,
                "preview for bundle snapshot {}",
                data.target_snapshot_id
            )?;
            if let Some(ref token) = data.confirm_token {
                writeln!(out, "confirm_token: {token}")?;
            }
        }
        WireRestorePhase::Applied => {
            writeln!(
                out,
                "imported {} file(s) from bundle snapshot {}",
                data.restored_count, data.target_snapshot_id
            )?;
            if let Some(ref safety) = data.safety_snapshot_id {
                writeln!(out, "safety_snapshot_id: {safety}")?;
            }
        }
    }
    for file in &data.files {
        let action = match file.action {
            WireRestoreAction::Restore => "restore",
            WireRestoreAction::Delete => "delete",
            WireRestoreAction::Create => "create",
            WireRestoreAction::SkipCredential => "skip_credential",
            WireRestoreAction::Unchanged => "unchanged",
        };
        if let Some(ref mapped) = file.mapped_target {
            writeln!(out, "  {action:<15} {} -> {mapped}", file.path)?;
        } else {
            writeln!(out, "  {action:<15} {}", file.path)?;
        }
    }
    Ok(())
}

/// Formats `bak init` onboarding output for terminals.
///
/// # Errors
///
/// Returns [`io::Error`] if writing fails.
pub(crate) fn write_init(out: &mut (impl Write + ?Sized), data: &InitData) -> io::Result<()> {
    writeln!(
        out,
        "init: dry_run={} store_ready={} scheduler={}",
        data.dry_run, data.store_ready, data.scheduler_action
    )?;
    writeln!(
        out,
        "agents: {}",
        if data.detected_agents.is_empty() {
            "(none detected)".to_owned()
        } else {
            data.detected_agents.join(", ")
        }
    )?;
    for snippet in &data.hook_snippets {
        writeln!(
            out,
            "[hook {} -> {}]\n{}",
            snippet.agent, snippet.target_path, snippet.snippet
        )?;
    }
    writeln!(out, "[mcp]\n{}", data.mcp_snippet)
}

/// Formats `bak config` for terminal output.
///
/// # Errors
///
/// Returns [`io::Error`] if writing fails.
pub(crate) fn write_config(out: &mut (impl Write + ?Sized), data: &ConfigData) -> io::Result<()> {
    if data.action == "get"
        && let Some(ref value) = data.value
    {
        return writeln!(out, "{value}");
    }
    writeln!(out, "include_credentials = {}", data.include_credentials)?;
    if let Some(ref ts) = data.include_credentials_enabled_at {
        writeln!(out, "include_credentials_enabled_at = \"{ts}\"")?;
    }
    writeln!(out, "debounce_seconds = {}", data.debounce_seconds)?;
    writeln!(
        out,
        "volatile_debounce_seconds = {}",
        data.volatile_debounce_seconds
    )?;
    writeln!(out, "symlink_policy = \"{}\"", data.symlink_policy)
}

const fn backend_label(backend: WireSchedulerBackend) -> &'static str {
    match backend {
        WireSchedulerBackend::SystemdUser => "systemd-user",
        WireSchedulerBackend::Launchd => "launchd",
        WireSchedulerBackend::TaskScheduler => "task-scheduler",
        WireSchedulerBackend::None => "none",
    }
}
