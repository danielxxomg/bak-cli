//! Wire-v1 adapters converting plain use-case outcomes into CLI JSON DTOs.

use super::{
    DiffOutcome, DiffStatusOutcome, ListOutcome, RestoreActionOutcome, RestoreOutcome,
    RestorePhaseOutcome, SchedulerBackendOutcome, SchedulerStatusOutcome, SnapOutcome,
    StatusOutcome, StatusStateOutcome,
};
use crate::wire::{
    DiffData, FileDiffWire, LastSnapshotWire, ListData, RestoreData, RestoreFileWire,
    SchedulerWire, SecurityWire, SnapData, SnapshotSummaryWire, StatusData, WireDiffStatus,
    WireRestoreAction, WireRestorePhase, WireSchedulerBackend, WireStatusState,
};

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
        backend: match outcome.backend {
            SchedulerBackendOutcome::SystemdUser => WireSchedulerBackend::SystemdUser,
            SchedulerBackendOutcome::Launchd => WireSchedulerBackend::Launchd,
            SchedulerBackendOutcome::TaskScheduler => WireSchedulerBackend::TaskScheduler,
            SchedulerBackendOutcome::None => WireSchedulerBackend::None,
        },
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
        phase: match outcome.phase {
            RestorePhaseOutcome::Preview => WireRestorePhase::Preview,
            RestorePhaseOutcome::Applied => WireRestorePhase::Applied,
        },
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
