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

#[cfg(test)]
mod tests {
    use crate::wire::{
        DoctorCheckWire, FileDiffWire, HookSnippetWire, ImportFileWire, LastSnapshotWire,
        OmarchyExclusionsWire, RestoreFileWire, SchedulerWire, SecurityWire, SnapshotSummaryWire,
        WireReason,
    };

    use super::*;

    fn render(f: impl FnOnce(&mut Vec<u8>) -> io::Result<()>) -> String {
        let mut buf = Vec::new();
        f(&mut buf).unwrap();
        String::from_utf8(buf).unwrap()
    }

    fn sample_diff_file(
        path: &str,
        status: WireDiffStatus,
        hunk: Option<&str>,
        lines_added: u64,
        lines_removed: u64,
    ) -> FileDiffWire {
        FileDiffWire {
            path: path.to_owned(),
            agent: (path == "a").then(|| "claude".to_owned()),
            status,
            binary: false,
            redacted: status == WireDiffStatus::SkippedCredential,
            size_bytes: (path == "a").then_some(1),
            sha256_prefix: (path == "a").then(|| "abc".to_owned()),
            hunk: hunk.map(str::to_owned),
            lines_added,
            lines_removed,
        }
    }

    #[test]
    fn format_warnings_and_status_cover_all_branches() {
        let w = render(|out| write_warnings(out, &["first".to_owned(), "second".to_owned()]));
        assert_eq!(w, "warning: first\nwarning: second\n");

        let status_clean = render(|out| {
            write_status(
                out,
                &StatusData {
                    state: WireStatusState::Clean,
                    tracked_agents: vec!["claude".to_owned()],
                    drifted_count: 0,
                    last_snapshot: Some(LastSnapshotWire {
                        id: "snap_1".to_owned(),
                        created_at: "2026-12-26T00:00:00Z".to_owned(),
                        reason: WireReason::Manual,
                        file_count: 2,
                        dedup_bytes: 128,
                        contains_credentials: false,
                    }),
                    scheduler: SchedulerWire {
                        installed: true,
                        backend: WireSchedulerBackend::SystemdUser,
                        interval_seconds: Some(900),
                        last_run_at: None,
                        stale: false,
                    },
                    security: SecurityWire {
                        include_credentials: true,
                        include_credentials_enabled_at: Some("2026-12-25T00:00:00Z".to_owned()),
                        store_mode: "0700".to_owned(),
                    },
                },
            )
        });
        assert!(status_clean.contains("state: clean"));
        assert!(status_clean.contains("credentials: INCLUDED"));

        let status_uninit = render(|out| {
            write_status(
                out,
                &StatusData {
                    state: WireStatusState::Uninitialized,
                    tracked_agents: Vec::new(),
                    drifted_count: 0,
                    last_snapshot: None,
                    scheduler: SchedulerWire {
                        installed: false,
                        backend: WireSchedulerBackend::None,
                        interval_seconds: None,
                        last_run_at: None,
                        stale: false,
                    },
                    security: SecurityWire {
                        include_credentials: false,
                        include_credentials_enabled_at: None,
                        store_mode: "unknown".to_owned(),
                    },
                },
            )
        });
        assert!(status_uninit.contains("tracked agents: none"));
        assert!(status_uninit.contains("last snapshot: none"));
        assert!(status_uninit.contains("credentials: excluded"));
        assert_eq!(backend_label(WireSchedulerBackend::Launchd), "launchd");
        assert_eq!(
            backend_label(WireSchedulerBackend::TaskScheduler),
            "task-scheduler"
        );
    }

    #[test]
    fn format_snap_and_list_cover_all_branches() {
        let snap_created = render(|out| {
            write_snap(
                out,
                &SnapData {
                    created: true,
                    reason: WireReason::Manual,
                    snapshot_id: Some("snap_2".to_owned()),
                    contains_credentials: false,
                    skipped_count: 1,
                    dedup_bytes: 512,
                },
            )
        });
        assert!(snap_created.contains("created snapshot snap_2"));
        let snap_noop = render(|out| {
            write_snap(
                out,
                &SnapData {
                    created: false,
                    reason: WireReason::Scheduled,
                    snapshot_id: None,
                    contains_credentials: false,
                    skipped_count: 0,
                    dedup_bytes: 0,
                },
            )
        });
        assert!(snap_noop.contains("no snapshot created (latest=none"));

        assert_eq!(
            render(|out| write_list(
                out,
                &ListData {
                    limit: 10,
                    next_cursor: None,
                    snapshots: Vec::new(),
                }
            )),
            "no snapshots found\n"
        );
        let list_out = render(|out| {
            write_list(
                out,
                &ListData {
                    limit: 10,
                    next_cursor: Some("cur_1".to_owned()),
                    snapshots: vec![SnapshotSummaryWire {
                        id: "snap_1".to_owned(),
                        created_at: "2026-12-26T00:00:00Z".to_owned(),
                        reason: WireReason::Manual,
                        label: Some("base".to_owned()),
                        agents: vec!["claude".to_owned()],
                        file_count: 1,
                        dedup_bytes: 64,
                        contains_credentials: true,
                        contains_rotating_auth: false,
                    }],
                },
            )
        });
        assert!(list_out.contains("label=base creds"));
        assert!(list_out.contains("next cursor: cur_1"));
    }

    #[test]
    fn format_diff_covers_all_statuses() {
        assert!(
            render(|out| write_diff(
                out,
                &DiffData {
                    from: None,
                    to: "live".to_owned(),
                    stat_only: false,
                    max_lines: 100,
                    truncated: false,
                    files: Vec::new(),
                }
            ))
            .contains("no differences")
        );

        let diff_out = render(|out| {
            write_diff(
                out,
                &DiffData {
                    from: Some("snap_1".to_owned()),
                    to: "live".to_owned(),
                    stat_only: false,
                    max_lines: 100,
                    truncated: true,
                    files: vec![
                        sample_diff_file("a", WireDiffStatus::Added, Some("+x"), 1, 0),
                        sample_diff_file("b", WireDiffStatus::Removed, None, 0, 1),
                        sample_diff_file("c", WireDiffStatus::Modified, None, 1, 1),
                        sample_diff_file("d", WireDiffStatus::TypeChanged, None, 0, 0),
                        sample_diff_file("e", WireDiffStatus::SkippedCredential, None, 0, 0),
                        sample_diff_file("f", WireDiffStatus::Unchanged, None, 0, 0),
                    ],
                },
            )
        });
        assert!(diff_out.contains("+x"));
        assert!(diff_out.contains("(diff output truncated)"));
    }

    #[test]
    fn format_restore_and_import_cover_all_phases() {
        let restore_preview = render(|out| {
            write_restore(
                out,
                &RestoreData {
                    phase: WireRestorePhase::Preview,
                    target_snapshot_id: "snap_1".to_owned(),
                    confirm_token: Some("ctok_1".to_owned()),
                    expires_at: Some("2026-12-26T01:00:00Z".to_owned()),
                    safety_snapshot_id: None,
                    restored_count: 0,
                    skipped_credential_count: 0,
                    files: vec![
                        RestoreFileWire {
                            path: "a".to_owned(),
                            action: WireRestoreAction::Restore,
                            is_credential: false,
                        },
                        RestoreFileWire {
                            path: "b".to_owned(),
                            action: WireRestoreAction::Delete,
                            is_credential: false,
                        },
                        RestoreFileWire {
                            path: "c".to_owned(),
                            action: WireRestoreAction::Create,
                            is_credential: false,
                        },
                        RestoreFileWire {
                            path: "d".to_owned(),
                            action: WireRestoreAction::SkipCredential,
                            is_credential: true,
                        },
                        RestoreFileWire {
                            path: "e".to_owned(),
                            action: WireRestoreAction::Unchanged,
                            is_credential: false,
                        },
                    ],
                    warnings: Vec::new(),
                },
            )
        });
        assert!(restore_preview.contains("confirm token: ctok_1"));
        let restore_applied = render(|out| {
            write_restore(
                out,
                &RestoreData {
                    phase: WireRestorePhase::Applied,
                    target_snapshot_id: "snap_1".to_owned(),
                    confirm_token: None,
                    expires_at: None,
                    safety_snapshot_id: Some("snap_safe".to_owned()),
                    restored_count: 2,
                    skipped_credential_count: 0,
                    files: Vec::new(),
                    warnings: Vec::new(),
                },
            )
        });
        assert!(restore_applied.contains("safety snapshot: snap_safe"));
    }

    #[test]
    fn format_import_covers_all_phases() {
        let import_preview = render(|out| {
            write_import(
                out,
                &ImportData {
                    phase: WireRestorePhase::Preview,
                    target_snapshot_id: "snap_1".to_owned(),
                    confirm_token: Some("ctok_imp".to_owned()),
                    expires_at: None,
                    safety_snapshot_id: None,
                    restored_count: 0,
                    skipped_credential_count: 0,
                    files: vec![
                        ImportFileWire {
                            path: "a".to_owned(),
                            action: WireRestoreAction::Create,
                            is_credential: false,
                            mapped_target: Some("{{CONFIG}}/a".to_owned()),
                        },
                        ImportFileWire {
                            path: "b".to_owned(),
                            action: WireRestoreAction::Unchanged,
                            is_credential: false,
                            mapped_target: None,
                        },
                    ],
                    warnings: Vec::new(),
                    source_platform: Some("macos".to_owned()),
                    target_platform: Some("linux".to_owned()),
                    filtered_agents: Some(vec!["opencode".to_owned()]),
                },
            )
        });
        assert!(import_preview.contains("remap: macos -> linux"));
        assert!(import_preview.contains("a -> {{CONFIG}}/a"));
        let import_applied = render(|out| {
            write_import(
                out,
                &ImportData {
                    phase: WireRestorePhase::Applied,
                    target_snapshot_id: "snap_1".to_owned(),
                    confirm_token: None,
                    expires_at: None,
                    safety_snapshot_id: Some("snap_safe".to_owned()),
                    restored_count: 1,
                    skipped_credential_count: 0,
                    files: Vec::new(),
                    warnings: Vec::new(),
                    source_platform: None,
                    target_platform: None,
                    filtered_agents: None,
                },
            )
        });
        assert!(import_applied.contains("safety_snapshot_id: snap_safe"));
    }

    #[test]
    fn format_doctor_export_and_schedule_cover_all_branches() {
        let doctor = render(|out| {
            write_doctor(
                out,
                &DoctorData {
                    healthy: false,
                    checks: vec![
                        DoctorCheckWire {
                            id: "a".to_owned(),
                            status: WireCheckStatus::Pass,
                            message: "ok".to_owned(),
                            hint: None,
                        },
                        DoctorCheckWire {
                            id: "b".to_owned(),
                            status: WireCheckStatus::Warn,
                            message: "warn".to_owned(),
                            hint: Some("fix".to_owned()),
                        },
                        DoctorCheckWire {
                            id: "c".to_owned(),
                            status: WireCheckStatus::Fail,
                            message: "fail".to_owned(),
                            hint: None,
                        },
                        DoctorCheckWire {
                            id: "d".to_owned(),
                            status: WireCheckStatus::Skip,
                            message: "skip".to_owned(),
                            hint: None,
                        },
                    ],
                    v1_detected_read_only: false,
                    omarchy_exclusions: OmarchyExclusionsWire {
                        detected: false,
                        skipped_symlink_count: 0,
                        account_store_excluded: true,
                        rules: Vec::new(),
                    },
                    broken_symlinks: Vec::new(),
                    include_credentials: false,
                    include_credentials_enabled_at: None,
                },
            )
        });
        assert!(doctor.contains("[WARN] b: warn"));
        assert!(doctor.contains("hint: fix"));
        assert!(doctor.contains("[FAIL] c: fail"));
        assert!(doctor.contains("[SKIP] d: skip"));

        let export_out = render(|out| {
            write_export(
                out,
                &ExportData {
                    mode: "age",
                    snapshot_id: "snap_1".to_owned(),
                    dry_run: true,
                    entry_count: 2,
                    plaintext_bytes: 128,
                    ciphertext_bytes: None,
                    contains_credentials: false,
                    skipped_credential_count: 0,
                    bundle_filename: None,
                    bundle_sha256: None,
                    checksum_file_written: None,
                },
            )
        });
        assert!(export_out.contains("export mode=age snapshot=snap_1"));

        let sched = render(|out| {
            write_schedule(
                out,
                &ScheduleData {
                    action: "status",
                    profile: "default".to_owned(),
                    backend: WireSchedulerBackend::SystemdUser,
                    installed: true,
                    enabled: Some(true),
                    interval_seconds: Some(900),
                },
            )
        });
        assert!(sched.contains("backend=systemd-user"));
    }

    #[test]
    fn format_hook_init_and_config_cover_all_branches() {
        let hook = render(|out| {
            write_hook_info(
                out,
                &HookInfoData {
                    action: "install",
                    debounce_seconds: 15,
                    volatile_debounce_seconds: 900,
                    snippets: vec![HookSnippetWire {
                        agent: "claude",
                        target_path: ".claude/settings.json",
                        snippet: "{}".to_owned(),
                    }],
                },
            )
        });
        assert!(hook.contains("--- claude (.claude/settings.json) ---"));

        let init_out = render(|out| {
            write_init(
                out,
                &InitData {
                    dry_run: true,
                    detected_agents: Vec::new(),
                    store_ready: false,
                    scheduler_action: "skipped",
                    hook_snippets: vec![HookSnippetWire {
                        agent: "claude",
                        target_path: ".claude/settings.json",
                        snippet: "{}".to_owned(),
                    }],
                    mcp_snippet: "{}".to_owned(),
                    warnings: Vec::new(),
                },
            )
        });
        assert!(init_out.contains("agents: (none detected)"));

        let cfg_get = render(|out| {
            write_config(
                out,
                &ConfigData {
                    action: "get",
                    include_credentials: false,
                    include_credentials_enabled_at: None,
                    debounce_seconds: 15,
                    volatile_debounce_seconds: 900,
                    symlink_policy: "platform-default".to_owned(),
                    key: Some("debounce_seconds".to_owned()),
                    value: Some("15".to_owned()),
                },
            )
        });
        assert_eq!(cfg_get, "15\n");

        let cfg_show = render(|out| {
            write_config(
                out,
                &ConfigData {
                    action: "show",
                    include_credentials: true,
                    include_credentials_enabled_at: Some("2026-12-25T00:00:00Z".to_owned()),
                    debounce_seconds: 15,
                    volatile_debounce_seconds: 900,
                    symlink_policy: "skip".to_owned(),
                    key: None,
                    value: None,
                },
            )
        });
        assert!(cfg_show.contains("include_credentials_enabled_at = \"2026-12-25T00:00:00Z\""));
    }
}
