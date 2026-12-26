//! Adapter implementing `bak_mcp::BakService` directly over delivery-agnostic use cases in `ops.rs`.

use std::sync::Arc;

use bak_core::SnapshotReason;
use bak_mcp::{
    BakService, DiffData as McpDiffData, DiffRequest, DiffStatusDto, FileDiffDto, LastSnapshotDto,
    ListData as McpListData, ListRequest, McpConfig, RestoreActionDto,
    RestoreData as McpRestoreData, RestoreFileDto, RestorePhaseDto, RestorePreviewRequest,
    RestoreRequest, SchedulerBackendDto, SchedulerStatusDto, SecurityStatusDto, ServiceError,
    ServiceErrorCode, SnapData as McpSnapData, SnapRequest, SnapshotReasonDto, SnapshotRef,
    SnapshotSummaryDto, StatusData as McpStatusData, StatusStateDto,
};

use crate::app::AppContext;
use crate::ops::{
    self, DiffInput, DiffOutcome, DiffStatusOutcome, DiffTargetInput, ListInput, ListOutcome,
    RestoreActionOutcome, RestoreConfirmInput, RestoreOutcome, RestorePhaseOutcome,
    RestorePreviewInput, SchedulerBackendOutcome, SnapInput, SnapOutcome, StatusOutcome,
    StatusStateOutcome,
};
use crate::wire::{CliError, ErrorCode};

/// Synchronous [`BakService`] implementation delegating every operation to `ops.rs` use cases.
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
        let out = ops::use_case_status(&self.ctx, AppContext::now_unix()).map_err(map_cli_error)?;
        Ok(map_status(out.data))
    }

    fn list(&self, req: ListRequest) -> Result<McpListData, ServiceError> {
        let out = ops::use_case_list(
            &self.ctx,
            &ListInput {
                limit: req.limit,
                cursor: req.cursor,
                agent: req.agent,
            },
        )
        .map_err(map_cli_error)?;
        Ok(map_list(out.data))
    }

    fn diff(&self, req: DiffRequest) -> Result<McpDiffData, ServiceError> {
        let out = ops::use_case_diff(
            &self.ctx,
            &DiffInput {
                from: req
                    .from
                    .map(|r| DiffTargetInput::Snapshot(r.as_str().to_owned())),
                to: match req.to {
                    SnapshotRef::Live => DiffTargetInput::Live,
                    SnapshotRef::Snapshot(id) => DiffTargetInput::Snapshot(id.as_str().to_owned()),
                },
                path: req.path.map(|p| p.as_str().to_owned()),
                stat_only: req.stat_only,
                max_lines: req.max_lines,
                show_secrets: false,
                interactive_tty: false,
            },
        )
        .map_err(map_cli_error)?;
        Ok(map_diff(out.data))
    }

    fn snap(&self, req: SnapRequest) -> Result<McpSnapData, ServiceError> {
        let out = ops::use_case_snap(
            &self.ctx,
            &SnapInput {
                label: req.label,
                reason: SnapshotReason::Manual,
                if_changed: req.if_changed,
            },
            AppContext::now_unix(),
        )
        .map_err(map_cli_error)?;
        Ok(map_snap(out.data))
    }

    fn restore_preview(&self, req: RestorePreviewRequest) -> Result<McpRestoreData, ServiceError> {
        let out = ops::use_case_restore_dry_run(
            &self.ctx,
            &RestorePreviewInput {
                snapshot_id: req.snapshot_id.map(|id| id.as_str().to_owned()),
                paths: req.paths.map_or_else(Vec::new, |ps| {
                    ps.into_iter().map(|p| p.as_str().to_owned()).collect()
                }),
            },
            AppContext::now_unix(),
        )
        .map_err(map_cli_error)?;
        Ok(map_restore(out.data))
    }

    fn restore(&self, req: RestoreRequest) -> Result<McpRestoreData, ServiceError> {
        let out = ops::use_case_restore_confirm(
            &self.ctx,
            &RestoreConfirmInput {
                snapshot_id: req.snapshot_id.map(|id| id.as_str().to_owned()),
                paths: req.paths.map_or_else(Vec::new, |ps| {
                    ps.into_iter().map(|p| p.as_str().to_owned()).collect()
                }),
                confirm_token: req.confirm_token,
            },
            AppContext::now_unix(),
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

const fn map_reason(r: SnapshotReason) -> SnapshotReasonDto {
    match r {
        SnapshotReason::Manual => SnapshotReasonDto::Manual,
        SnapshotReason::Scheduled => SnapshotReasonDto::Scheduled,
        SnapshotReason::Hook => SnapshotReasonDto::Hook,
        SnapshotReason::PreRestore => SnapshotReasonDto::PreRestore,
        SnapshotReason::PreExport => SnapshotReasonDto::PreExport,
    }
}

fn map_status(data: StatusOutcome) -> McpStatusData {
    McpStatusData {
        state: match data.state {
            StatusStateOutcome::Clean => StatusStateDto::Clean,
            StatusStateOutcome::Drifted => StatusStateDto::Drifted,
            StatusStateOutcome::Uninitialized => StatusStateDto::Uninitialized,
            StatusStateOutcome::Degraded => StatusStateDto::Degraded,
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
                SchedulerBackendOutcome::SystemdUser => SchedulerBackendDto::SystemdUser,
                SchedulerBackendOutcome::Launchd => SchedulerBackendDto::Launchd,
                SchedulerBackendOutcome::TaskScheduler => SchedulerBackendDto::TaskScheduler,
                SchedulerBackendOutcome::None => SchedulerBackendDto::None,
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

fn map_snap(data: SnapOutcome) -> McpSnapData {
    McpSnapData {
        created: data.created,
        reason: map_reason(data.reason),
        snapshot_id: data.snapshot_id,
        contains_credentials: data.contains_credentials,
        skipped_count: data.skipped_count,
        dedup_bytes: data.dedup_bytes,
    }
}

fn map_list(data: ListOutcome) -> McpListData {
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

fn map_diff(data: DiffOutcome) -> McpDiffData {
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
                    DiffStatusOutcome::Added => DiffStatusDto::Added,
                    DiffStatusOutcome::Removed => DiffStatusDto::Removed,
                    DiffStatusOutcome::Modified => DiffStatusDto::Modified,
                    DiffStatusOutcome::TypeChanged => DiffStatusDto::TypeChanged,
                    DiffStatusOutcome::SkippedCredential => DiffStatusDto::SkippedCredential,
                    DiffStatusOutcome::Unchanged => DiffStatusDto::Unchanged,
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

fn map_restore(data: RestoreOutcome) -> McpRestoreData {
    McpRestoreData {
        phase: match data.phase {
            RestorePhaseOutcome::Preview => RestorePhaseDto::Preview,
            RestorePhaseOutcome::Applied => RestorePhaseDto::Applied,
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
                    RestoreActionOutcome::Restore => RestoreActionDto::Restore,
                    RestoreActionOutcome::Delete => RestoreActionDto::Delete,
                    RestoreActionOutcome::Create => RestoreActionDto::Create,
                    RestoreActionOutcome::SkipCredential => RestoreActionDto::SkipCredential,
                    RestoreActionOutcome::Unchanged => RestoreActionDto::Unchanged,
                },
                is_credential: f.is_credential,
            })
            .collect(),
        warnings: data.warnings,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use bak_core::{OsPlatform, SnapshotId};
    use bak_os::{EnvPaths, OsFs};
    use tempfile::TempDir;

    use super::*;

    fn isolated_service(temp: &TempDir) -> (CliBakService, std::path::PathBuf) {
        let root = temp.path();
        let home_dir = root.join("home");
        let config_root = root.join("config");
        let data_root = root.join("data");
        let state_root = root.join("state");
        let opencode_dir = config_root.join("opencode");
        fs::create_dir_all(&home_dir).unwrap();
        fs::create_dir_all(&opencode_dir).unwrap();
        fs::create_dir_all(&data_root).unwrap();
        fs::create_dir_all(&state_root).unwrap();
        let oc_file = opencode_dir.join("opencode.json");
        fs::write(&oc_file, r#"{"theme":"nord"}"#).unwrap();

        let ctx = AppContext {
            paths: EnvPaths {
                platform: OsPlatform::Linux,
                config_file: config_root.join("bak/v2/config.toml"),
                store_dir: data_root.join("bak/v2/store"),
                state_dir: state_root.join("bak/v2"),
                v1_legacy_config_hint: config_root.join("bak/config.json"),
                home_dir,
                config_root,
                data_root,
                state_root,
            },
            env_overrides: Vec::new(),
            fs: OsFs::new(),
        };
        (CliBakService::new(ctx), oc_file)
    }

    #[test]
    fn cli_bak_service_roundtrips_status_snap_list_diff_and_restore() {
        let temp = TempDir::new().unwrap();
        let (svc, oc_file) = isolated_service(&temp);

        let initial_status = svc.status().unwrap();
        assert_eq!(initial_status.state, StatusStateDto::Uninitialized);

        let snap = svc
            .snap(SnapRequest {
                label: Some("baseline".to_owned()),
                if_changed: true,
            })
            .unwrap();
        assert!(snap.created);
        let snap_id = snap.snapshot_id.unwrap();

        let list = svc
            .list(ListRequest {
                limit: 10,
                cursor: None,
                agent: Some("opencode".to_owned()),
            })
            .unwrap();
        assert_eq!(list.snapshots.len(), 1);
        assert_eq!(list.snapshots[0].id, snap_id);

        fs::write(&oc_file, r#"{"theme":"gruvbox"}"#).unwrap();
        let diff = svc
            .diff(DiffRequest {
                from: Some(SnapshotRef::Snapshot(SnapshotId::parse(&snap_id).unwrap())),
                to: SnapshotRef::Live,
                path: None,
                stat_only: false,
                max_lines: 100,
            })
            .unwrap();
        assert_eq!(diff.files.len(), 1);
        assert_eq!(diff.files[0].status, DiffStatusDto::Modified);

        let preview = svc
            .restore_preview(RestorePreviewRequest {
                snapshot_id: Some(SnapshotId::parse(&snap_id).unwrap()),
                paths: None,
            })
            .unwrap();
        assert_eq!(preview.phase, RestorePhaseDto::Preview);
        let token = preview.confirm_token.unwrap();

        let applied = svc
            .restore(RestoreRequest {
                snapshot_id: Some(SnapshotId::parse(&snap_id).unwrap()),
                paths: None,
                confirm_token: token,
            })
            .unwrap();
        assert_eq!(applied.phase, RestorePhaseDto::Applied);
        assert_eq!(applied.restored_count, 1);
        assert_eq!(fs::read_to_string(&oc_file).unwrap(), r#"{"theme":"nord"}"#);
    }

    #[test]
    fn map_cli_error_and_reason_cover_all_variants() {
        let pairs = [
            (ErrorCode::DriftConflict, ServiceErrorCode::DriftConflict),
            (ErrorCode::TokenExpired, ServiceErrorCode::TokenExpired),
            (
                ErrorCode::CredentialPolicyBlocked,
                ServiceErrorCode::CredentialPolicyBlocked,
            ),
            (
                ErrorCode::EncryptionRequired,
                ServiceErrorCode::EncryptionRequired,
            ),
            (
                ErrorCode::ValidationError,
                ServiceErrorCode::ValidationError,
            ),
            (ErrorCode::IoError, ServiceErrorCode::IoError),
            (ErrorCode::CasCorrupt, ServiceErrorCode::CasCorrupt),
            (ErrorCode::LockBusy, ServiceErrorCode::LockBusy),
            (ErrorCode::EnvMissing, ServiceErrorCode::EnvMissing),
            (
                ErrorCode::UnsupportedOperation,
                ServiceErrorCode::UnsupportedOperation,
            ),
            (
                ErrorCode::ScanFoundSecrets,
                ServiceErrorCode::ScanFoundSecrets,
            ),
        ];
        for (src, expected) in pairs {
            let err = map_cli_error(CliError::new(
                src,
                "sample error",
                true,
                Some("try again".to_owned()),
            ));
            assert_eq!(err.code, expected);
            assert!(err.retryable);
        }

        assert_eq!(
            map_reason(SnapshotReason::Manual),
            SnapshotReasonDto::Manual
        );
        assert_eq!(
            map_reason(SnapshotReason::Scheduled),
            SnapshotReasonDto::Scheduled
        );
        assert_eq!(map_reason(SnapshotReason::Hook), SnapshotReasonDto::Hook);
        assert_eq!(
            map_reason(SnapshotReason::PreRestore),
            SnapshotReasonDto::PreRestore
        );
        assert_eq!(
            map_reason(SnapshotReason::PreExport),
            SnapshotReasonDto::PreExport
        );
    }
}
