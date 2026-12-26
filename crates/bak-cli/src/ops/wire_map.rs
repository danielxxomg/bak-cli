//! Wire-v1 adapters converting plain use-case outcomes into CLI JSON DTOs.

use super::{
    ConfigOutcome, DiffOutcome, DiffStatusOutcome, DoctorCheckOutcome, DoctorCheckStatusOutcome,
    DoctorOutcome, ExportOutcome, HookInfoOutcome, HookSnippetOutcome, ImportOutcome, ListOutcome,
    RestoreActionOutcome, RestoreOutcome, RestorePhaseOutcome, ScheduleOutcome,
    SchedulerBackendOutcome, SchedulerStatusOutcome, SnapOutcome, StatusOutcome,
    StatusStateOutcome,
};
use crate::wire::{
    BrokenSymlinkWire, ConfigData, DiffData, DoctorCheckWire, DoctorData, ExportData, FileDiffWire,
    HookDecision, HookInfoData, HookSnippetWire, ImportData, ImportFileWire, LastSnapshotWire,
    ListData, OmarchyExclusionsWire, RestoreData, RestoreFileWire, ScheduleData, SchedulerWire,
    SecurityWire, SnapData, SnapshotSummaryWire, StatusData, WireCheckStatus, WireDiffStatus,
    WireRestoreAction, WireRestorePhase, WireSchedulerBackend, WireStatusState,
};

pub(crate) const fn scheduler_backend_to_wire(
    backend: SchedulerBackendOutcome,
) -> WireSchedulerBackend {
    match backend {
        SchedulerBackendOutcome::SystemdUser => WireSchedulerBackend::SystemdUser,
        SchedulerBackendOutcome::Launchd => WireSchedulerBackend::Launchd,
        SchedulerBackendOutcome::TaskScheduler => WireSchedulerBackend::TaskScheduler,
        SchedulerBackendOutcome::None => WireSchedulerBackend::None,
    }
}

pub(crate) const fn restore_phase_to_wire(phase: RestorePhaseOutcome) -> WireRestorePhase {
    match phase {
        RestorePhaseOutcome::Preview => WireRestorePhase::Preview,
        RestorePhaseOutcome::Applied => WireRestorePhase::Applied,
    }
}

pub(crate) fn status_outcome_to_wire(outcome: StatusOutcome) -> StatusData {
    StatusData {
        state: match outcome.state {
            StatusStateOutcome::Clean => WireStatusState::Clean,
            StatusStateOutcome::Drifted => WireStatusState::Drifted,
            StatusStateOutcome::Uninitialized => WireStatusState::Uninitialized,
            StatusStateOutcome::Degraded => WireStatusState::Degraded,
        },
        tracked_agents: outcome.tracked_agents,
        drifted_count: outcome.drifted_count,
        last_snapshot: outcome.last_snapshot.map(|s| LastSnapshotWire {
            id: s.id,
            created_at: s.created_at,
            reason: s.reason.into(),
            file_count: s.file_count,
            dedup_bytes: s.dedup_bytes,
            contains_credentials: s.contains_credentials,
        }),
        scheduler: scheduler_outcome_to_wire(outcome.scheduler),
        security: SecurityWire {
            include_credentials: outcome.security.include_credentials,
            include_credentials_enabled_at: outcome.security.include_credentials_enabled_at,
            store_mode: outcome.security.store_mode,
        },
    }
}

pub(crate) fn scheduler_outcome_to_wire(outcome: SchedulerStatusOutcome) -> SchedulerWire {
    SchedulerWire {
        installed: outcome.installed,
        backend: scheduler_backend_to_wire(outcome.backend),
        interval_seconds: outcome.interval_seconds,
        last_run_at: outcome.last_run_at,
        stale: outcome.stale,
    }
}

pub(crate) fn snap_outcome_to_wire(outcome: SnapOutcome) -> SnapData {
    SnapData {
        created: outcome.created,
        reason: outcome.reason.into(),
        snapshot_id: outcome.snapshot_id,
        contains_credentials: outcome.contains_credentials,
        skipped_count: outcome.skipped_count,
        dedup_bytes: outcome.dedup_bytes,
    }
}

pub(crate) fn list_outcome_to_wire(outcome: ListOutcome) -> ListData {
    ListData {
        limit: outcome.limit,
        next_cursor: outcome.next_cursor,
        snapshots: outcome
            .snapshots
            .into_iter()
            .map(|s| SnapshotSummaryWire {
                id: s.id,
                created_at: s.created_at,
                reason: s.reason.into(),
                label: s.label,
                agents: s.agents,
                file_count: s.file_count,
                dedup_bytes: s.dedup_bytes,
                contains_credentials: s.contains_credentials,
                contains_rotating_auth: s.contains_rotating_auth,
            })
            .collect(),
    }
}

pub(crate) fn diff_outcome_to_wire(outcome: DiffOutcome) -> DiffData {
    DiffData {
        from: outcome.from,
        to: outcome.to,
        stat_only: outcome.stat_only,
        max_lines: outcome.max_lines,
        truncated: outcome.truncated,
        files: outcome
            .files
            .into_iter()
            .map(|f| FileDiffWire {
                path: f.path,
                agent: f.agent,
                status: match f.status {
                    DiffStatusOutcome::Added => WireDiffStatus::Added,
                    DiffStatusOutcome::Removed => WireDiffStatus::Removed,
                    DiffStatusOutcome::Modified => WireDiffStatus::Modified,
                    DiffStatusOutcome::TypeChanged => WireDiffStatus::TypeChanged,
                    DiffStatusOutcome::SkippedCredential => WireDiffStatus::SkippedCredential,
                    DiffStatusOutcome::Unchanged => WireDiffStatus::Unchanged,
                },
                binary: f.binary,
                redacted: f.redacted,
                size_bytes: f.size_bytes,
                sha256_prefix: f.sha256_prefix,
                hunk: f.hunk,
                lines_added: f.lines_added,
                lines_removed: f.lines_removed,
            })
            .collect(),
    }
}

pub(crate) const fn restore_action_to_wire(action: RestoreActionOutcome) -> WireRestoreAction {
    match action {
        RestoreActionOutcome::Restore => WireRestoreAction::Restore,
        RestoreActionOutcome::Delete => WireRestoreAction::Delete,
        RestoreActionOutcome::Create => WireRestoreAction::Create,
        RestoreActionOutcome::SkipCredential => WireRestoreAction::SkipCredential,
        RestoreActionOutcome::Unchanged => WireRestoreAction::Unchanged,
    }
}

pub(crate) fn restore_outcome_to_wire(outcome: RestoreOutcome) -> RestoreData {
    RestoreData {
        phase: restore_phase_to_wire(outcome.phase),
        target_snapshot_id: outcome.target_snapshot_id,
        confirm_token: outcome.confirm_token,
        expires_at: outcome.expires_at,
        safety_snapshot_id: outcome.safety_snapshot_id,
        restored_count: outcome.restored_count,
        skipped_credential_count: outcome.skipped_credential_count,
        files: outcome
            .files
            .into_iter()
            .map(|f| RestoreFileWire {
                path: f.path,
                action: restore_action_to_wire(f.action),
                is_credential: f.is_credential,
            })
            .collect(),
        warnings: outcome.warnings,
    }
}

pub(crate) fn export_outcome_to_wire(outcome: ExportOutcome) -> ExportData {
    ExportData {
        mode: outcome.mode,
        snapshot_id: outcome.snapshot_id,
        dry_run: outcome.dry_run,
        entry_count: outcome.entry_count,
        plaintext_bytes: outcome.plaintext_bytes,
        ciphertext_bytes: outcome.ciphertext_bytes,
        contains_credentials: outcome.contains_credentials,
        skipped_credential_count: outcome.skipped_credential_count,
        bundle_filename: outcome.bundle_filename,
        bundle_sha256: outcome.bundle_sha256,
        checksum_file_written: outcome.checksum_file_written,
    }
}

pub(crate) fn import_outcome_to_wire(outcome: ImportOutcome) -> ImportData {
    ImportData {
        phase: restore_phase_to_wire(outcome.phase),
        target_snapshot_id: outcome.target_snapshot_id,
        confirm_token: outcome.confirm_token,
        expires_at: outcome.expires_at,
        safety_snapshot_id: outcome.safety_snapshot_id,
        restored_count: outcome.restored_count,
        skipped_credential_count: outcome.skipped_credential_count,
        files: outcome
            .files
            .into_iter()
            .map(|f| ImportFileWire {
                path: f.path,
                action: restore_action_to_wire(f.action),
                is_credential: f.is_credential,
                mapped_target: f.mapped_target,
            })
            .collect(),
        warnings: outcome.warnings,
        source_platform: outcome.source_platform,
        target_platform: outcome.target_platform,
        filtered_agents: outcome.filtered_agents,
    }
}

fn doctor_check_to_wire(check: DoctorCheckOutcome) -> DoctorCheckWire {
    DoctorCheckWire {
        id: check.id,
        status: match check.status {
            DoctorCheckStatusOutcome::Pass => WireCheckStatus::Pass,
            DoctorCheckStatusOutcome::Warn => WireCheckStatus::Warn,
            DoctorCheckStatusOutcome::Fail => WireCheckStatus::Fail,
            DoctorCheckStatusOutcome::Skip => WireCheckStatus::Skip,
        },
        message: check.message,
        hint: check.hint,
    }
}

pub(crate) fn doctor_outcome_to_wire(outcome: DoctorOutcome) -> DoctorData {
    DoctorData {
        healthy: outcome.healthy,
        checks: outcome
            .checks
            .into_iter()
            .map(doctor_check_to_wire)
            .collect(),
        v1_detected_read_only: outcome.v1_detected_read_only,
        omarchy_exclusions: OmarchyExclusionsWire {
            detected: outcome.omarchy_exclusions.detected,
            skipped_symlink_count: outcome.omarchy_exclusions.skipped_symlink_count,
            account_store_excluded: outcome.omarchy_exclusions.account_store_excluded,
            rules: outcome.omarchy_exclusions.rules,
        },
        broken_symlinks: outcome
            .broken_symlinks
            .into_iter()
            .map(|s| BrokenSymlinkWire {
                path: s.path,
                agent: s.agent,
                reason: s.reason,
            })
            .collect(),
        include_credentials: outcome.include_credentials,
        include_credentials_enabled_at: outcome.include_credentials_enabled_at,
    }
}

pub(crate) fn schedule_outcome_to_wire(outcome: ScheduleOutcome) -> ScheduleData {
    ScheduleData {
        action: outcome.action,
        profile: outcome.profile,
        backend: scheduler_backend_to_wire(outcome.backend),
        installed: outcome.installed,
        enabled: outcome.enabled,
        interval_seconds: outcome.interval_seconds,
    }
}

pub(crate) fn hook_snippet_outcome_to_wire(snippet: HookSnippetOutcome) -> HookSnippetWire {
    HookSnippetWire {
        agent: snippet.agent,
        target_path: snippet.target_path,
        snippet: snippet.snippet,
    }
}

pub(crate) fn hook_info_outcome_to_wire(outcome: HookInfoOutcome) -> HookInfoData {
    HookInfoData {
        action: outcome.action,
        debounce_seconds: outcome.debounce_seconds,
        volatile_debounce_seconds: outcome.volatile_debounce_seconds,
        snippets: outcome
            .snippets
            .into_iter()
            .map(hook_snippet_outcome_to_wire)
            .collect(),
    }
}

pub(crate) fn hook_decision_to_wire(
    decision: &'static str,
    reason: Option<String>,
) -> HookDecision {
    HookDecision { decision, reason }
}

pub(crate) fn config_outcome_to_wire(outcome: ConfigOutcome) -> ConfigData {
    ConfigData {
        action: outcome.action,
        include_credentials: outcome.include_credentials,
        include_credentials_enabled_at: outcome.include_credentials_enabled_at,
        debounce_seconds: outcome.debounce_seconds,
        volatile_debounce_seconds: outcome.volatile_debounce_seconds,
        symlink_policy: outcome.symlink_policy,
        key: outcome.key,
        value: outcome.value,
    }
}
