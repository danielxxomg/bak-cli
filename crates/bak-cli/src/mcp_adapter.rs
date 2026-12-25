//! Adapter implementing `bak_mcp::BakService` directly over synchronous `ops.rs`.

use std::sync::Arc;

use bak_mcp::{
    BakService, DiffData as McpDiffData, DiffRequest, DiffStatusDto, FileDiffDto, LastSnapshotDto,
    ListData as McpListData, ListRequest, McpConfig, RestoreActionDto,
    RestoreData as McpRestoreData, RestoreFileDto, RestorePhaseDto, RestorePreviewRequest,
    RestoreRequest, SchedulerBackendDto, SchedulerStatusDto, SecurityStatusDto, ServiceError,
    ServiceErrorCode, SnapData as McpSnapData, SnapRequest, SnapshotReasonDto, SnapshotRef,
    SnapshotSummaryDto, StatusData as McpStatusData, StatusStateDto,
};

use crate::app::AppContext;
use crate::cli::{DiffArgs, ListArgs, ReasonArg, RestoreArgs, SnapArgs};
use crate::ops;
use crate::wire::{
    CliError, DiffData, ErrorCode, ListData, RestoreData, SnapData, StatusData, WireDiffStatus,
    WireReason, WireRestoreAction, WireRestorePhase, WireSchedulerBackend, WireStatusState,
};

/// Synchronous [`BakService`] implementation delegating every operation to `ops.rs`.
pub(crate) struct CliBakService {
    ctx: AppContext,
}

impl CliBakService {
    /// Wraps `ctx` as an MCP service implementation.
    #[must_use]
    pub(crate) const fn new(ctx: AppContext) -> Self {
        Self { ctx }
    }
}

/// Runs the stdio MCP server using `ctx` and `allow_restore`.
///
/// # Errors
///
/// Returns [`bak_mcp::McpError`] if runtime initialization or transport execution fails.
pub(crate) fn run_mcp(ctx: AppContext, allow_restore: bool) -> Result<(), bak_mcp::McpError> {
    let service: Arc<dyn BakService> = Arc::new(CliBakService::new(ctx));
    bak_mcp::serve_stdio(service, McpConfig { allow_restore })
}

impl BakService for CliBakService {
    fn status(&self) -> Result<McpStatusData, ServiceError> {
        let out = ops::run_status(&self.ctx).map_err(map_cli_error)?;
        Ok(map_status(out.data))
    }

    fn list(&self, req: ListRequest) -> Result<McpListData, ServiceError> {
        let out = ops::run_list(
            &self.ctx,
            &ListArgs {
                limit: req.limit,
                cursor: req.cursor,
                agent: req.agent,
                json: true,
            },
        )
        .map_err(map_cli_error)?;
        Ok(map_list(out.data))
    }

    fn diff(&self, req: DiffRequest) -> Result<McpDiffData, ServiceError> {
        let out = ops::run_diff(
            &self.ctx,
            &DiffArgs {
                from: req.from.map(|r| r.as_str().to_owned()),
                to: Some(match req.to {
                    SnapshotRef::Live => "live".to_owned(),
                    SnapshotRef::Snapshot(id) => id.as_str().to_owned(),
                }),
                path: req.path.map(|p| p.as_str().to_owned()),
                stat: req.stat_only,
                max_lines: req.max_lines,
                show_secrets: false,
                json: true,
            },
            true,
        )
        .map_err(map_cli_error)?;
        Ok(map_diff(out.data))
    }

    fn snap(&self, req: SnapRequest) -> Result<McpSnapData, ServiceError> {
        let out = ops::run_snap(
            &self.ctx,
            &SnapArgs {
                label: req.label,
                reason: ReasonArg::Manual,
                if_changed: req.if_changed,
                json: true,
            },
        )
        .map_err(map_cli_error)?;
        Ok(map_snap(out.data))
    }

    fn restore_preview(&self, req: RestorePreviewRequest) -> Result<McpRestoreData, ServiceError> {
        let out = ops::run_restore(
            &self.ctx,
            &RestoreArgs {
                snapshot_id: req.snapshot_id.map(|id| id.as_str().to_owned()),
                paths: req.paths.map_or_else(Vec::new, |ps| {
                    ps.into_iter().map(|p| p.as_str().to_owned()).collect()
                }),
                dry_run: true,
                confirm_token: None,
                json: true,
            },
        )
        .map_err(map_cli_error)?;
        Ok(map_restore(out.data))
    }

    fn restore(&self, req: RestoreRequest) -> Result<McpRestoreData, ServiceError> {
        let out = ops::run_restore(
            &self.ctx,
            &RestoreArgs {
                snapshot_id: req.snapshot_id.map(|id| id.as_str().to_owned()),
                paths: req.paths.map_or_else(Vec::new, |ps| {
                    ps.into_iter().map(|p| p.as_str().to_owned()).collect()
                }),
                dry_run: false,
                confirm_token: Some(req.confirm_token),
                json: true,
            },
        )
        .map_err(map_cli_error)?;
        Ok(map_restore(out.data))
    }
}

fn map_cli_error(err: CliError) -> ServiceError {
    let code = match err.code {
        ErrorCode::DriftConflict => ServiceErrorCode::DriftConflict,
        ErrorCode::TokenExpired => ServiceErrorCode::TokenExpired,
        ErrorCode::CredentialPolicyBlocked => ServiceErrorCode::CredentialPolicyBlocked,
        ErrorCode::EncryptionRequired => ServiceErrorCode::EncryptionRequired,
        ErrorCode::ValidationError => ServiceErrorCode::ValidationError,
        ErrorCode::IoError => ServiceErrorCode::IoError,
        ErrorCode::CasCorrupt => ServiceErrorCode::CasCorrupt,
        ErrorCode::LockBusy => ServiceErrorCode::LockBusy,
        ErrorCode::EnvMissing => ServiceErrorCode::EnvMissing,
        ErrorCode::UnsupportedOperation => ServiceErrorCode::UnsupportedOperation,
        ErrorCode::ScanFoundSecrets => ServiceErrorCode::ScanFoundSecrets,
    };
    ServiceError::new(code, err.message, err.retryable, err.hint)
}

const fn map_reason(r: WireReason) -> SnapshotReasonDto {
    match r {
        WireReason::Manual => SnapshotReasonDto::Manual,
        WireReason::Scheduled => SnapshotReasonDto::Scheduled,
        WireReason::Hook => SnapshotReasonDto::Hook,
        WireReason::PreRestore => SnapshotReasonDto::PreRestore,
        WireReason::PreExport => SnapshotReasonDto::PreExport,
    }
}

fn map_status(data: StatusData) -> McpStatusData {
    McpStatusData {
        state: match data.state {
            WireStatusState::Clean => StatusStateDto::Clean,
            WireStatusState::Drifted => StatusStateDto::Drifted,
            WireStatusState::Uninitialized => StatusStateDto::Uninitialized,
            WireStatusState::Degraded => StatusStateDto::Degraded,
        },
        tracked_agents: data.tracked_agents,
        drifted_count: data.drifted_count,
        last_snapshot: data.last_snapshot.map(|s| LastSnapshotDto {
            id: s.id,
            created_at: s.created_at,
            reason: map_reason(s.reason),
            file_count: s.file_count,
            dedup_bytes: s.dedup_bytes,
            contains_credentials: s.contains_credentials,
        }),
        scheduler: SchedulerStatusDto {
            installed: data.scheduler.installed,
            backend: match data.scheduler.backend {
                WireSchedulerBackend::SystemdUser => SchedulerBackendDto::SystemdUser,
                WireSchedulerBackend::Launchd => SchedulerBackendDto::Launchd,
                WireSchedulerBackend::TaskScheduler => SchedulerBackendDto::TaskScheduler,
                WireSchedulerBackend::None => SchedulerBackendDto::None,
            },
            interval_seconds: data.scheduler.interval_seconds,
            last_run_at: data.scheduler.last_run_at,
            stale: data.scheduler.stale,
        },
        security: SecurityStatusDto {
            include_credentials: data.security.include_credentials,
            include_credentials_enabled_at: data.security.include_credentials_enabled_at,
            store_mode: data.security.store_mode,
        },
    }
}

fn map_snap(data: SnapData) -> McpSnapData {
    McpSnapData {
        created: data.created,
        reason: map_reason(data.reason),
        snapshot_id: data.snapshot_id,
        contains_credentials: data.contains_credentials,
        skipped_count: data.skipped_count,
        dedup_bytes: data.dedup_bytes,
    }
}

fn map_list(data: ListData) -> McpListData {
    McpListData {
        limit: data.limit,
        next_cursor: data.next_cursor,
        snapshots: data
            .snapshots
            .into_iter()
            .map(|s| SnapshotSummaryDto {
                id: s.id,
                created_at: s.created_at,
                reason: map_reason(s.reason),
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

fn map_diff(data: DiffData) -> McpDiffData {
    McpDiffData {
        from: data.from,
        to: data.to,
        stat_only: data.stat_only,
        max_lines: data.max_lines,
        truncated: data.truncated,
        files: data
            .files
            .into_iter()
            .map(|f| FileDiffDto {
                path: f.path,
                agent: f.agent,
                status: match f.status {
                    WireDiffStatus::Added => DiffStatusDto::Added,
                    WireDiffStatus::Removed => DiffStatusDto::Removed,
                    WireDiffStatus::Modified => DiffStatusDto::Modified,
                    WireDiffStatus::TypeChanged => DiffStatusDto::TypeChanged,
                    WireDiffStatus::SkippedCredential => DiffStatusDto::SkippedCredential,
                    WireDiffStatus::Unchanged => DiffStatusDto::Unchanged,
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

fn map_restore(data: RestoreData) -> McpRestoreData {
    McpRestoreData {
        phase: match data.phase {
            WireRestorePhase::Preview => RestorePhaseDto::Preview,
            WireRestorePhase::Applied => RestorePhaseDto::Applied,
        },
        target_snapshot_id: data.target_snapshot_id,
        confirm_token: data.confirm_token,
        expires_at: data.expires_at,
        safety_snapshot_id: data.safety_snapshot_id,
        restored_count: data.restored_count,
        skipped_credential_count: data.skipped_credential_count,
        files: data
            .files
            .into_iter()
            .map(|f| RestoreFileDto {
                path: f.path,
                action: match f.action {
                    WireRestoreAction::Restore => RestoreActionDto::Restore,
                    WireRestoreAction::Delete => RestoreActionDto::Delete,
                    WireRestoreAction::Create => RestoreActionDto::Create,
                    WireRestoreAction::SkipCredential => RestoreActionDto::SkipCredential,
                    WireRestoreAction::Unchanged => RestoreActionDto::Unchanged,
                },
                is_credential: f.is_credential,
            })
            .collect(),
        warnings: data.warnings,
    }
}
