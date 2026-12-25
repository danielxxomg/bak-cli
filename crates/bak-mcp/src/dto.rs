//! Wire/v1 DTOs matching `schemas/v1/{status,snap,list,diff,restore}.schema.json`.
//!
//! Field names, nullability, enum serializations, and `deny_unknown_fields` mirror
//! the frozen JSON schemas so MCP `outputSchema` and `structuredContent` match the
//! CLI `--json` `data` objects identically.

use bak_core::SnapshotReason;
use rmcp::schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Snapshot creation trigger matching `snapshotReason` in `schemas/v1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
#[schemars(crate = "rmcp::schemars")]
pub enum SnapshotReasonDto {
    /// Explicit user- or MCP-triggered checkpoint.
    Manual,
    /// Native OS scheduler snapshot.
    Scheduled,
    /// Synchronous agent hook snapshot.
    Hook,
    /// Mandatory safety checkpoint taken before restoring live files.
    PreRestore,
    /// Safety checkpoint taken before exporting a bundle.
    PreExport,
}

impl From<SnapshotReason> for SnapshotReasonDto {
    fn from(reason: SnapshotReason) -> Self {
        match reason {
            SnapshotReason::Manual => Self::Manual,
            SnapshotReason::Scheduled => Self::Scheduled,
            SnapshotReason::Hook => Self::Hook,
            SnapshotReason::PreRestore => Self::PreRestore,
            SnapshotReason::PreExport => Self::PreExport,
        }
    }
}

/// Overall repository state reported by `bak_status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(crate = "rmcp::schemars")]
pub enum StatusStateDto {
    /// Live config matches the latest snapshot.
    Clean,
    /// Live config differs from the latest snapshot.
    Drifted,
    /// No snapshot store has been initialized yet.
    Uninitialized,
    /// Store or scheduler requires attention.
    Degraded,
}

/// Native OS scheduler backend reported by `bak_status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
#[schemars(crate = "rmcp::schemars")]
pub enum SchedulerBackendDto {
    /// Linux `systemd --user` timer.
    SystemdUser,
    /// macOS `launchd` `LaunchAgent`.
    Launchd,
    /// Windows Task Scheduler job.
    TaskScheduler,
    /// No native scheduler installed or detected.
    None,
}

/// Summary of the most recent snapshot embedded inside [`StatusData`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "rmcp::schemars")]
pub struct LastSnapshotDto {
    /// Snapshot ID (`snap_<YYYYMMDDTHHMMSSZ>_<hash8>`).
    pub id: String,
    /// RFC 3339 UTC timestamp.
    pub created_at: String,
    /// Snapshot trigger reason.
    pub reason: SnapshotReasonDto,
    /// Number of tracked entries recorded.
    pub file_count: u64,
    /// Deduplicated compressed bytes stored.
    pub dedup_bytes: u64,
    /// Whether at least one credential-flagged file was captured.
    pub contains_credentials: bool,
}

/// Native scheduler health embedded inside [`StatusData`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "rmcp::schemars")]
pub struct SchedulerStatusDto {
    /// Whether a periodic scheduler entry is installed.
    pub installed: bool,
    /// Detected scheduler backend.
    pub backend: SchedulerBackendDto,
    /// Configured run interval in seconds, or `null` when unavailable.
    pub interval_seconds: Option<u64>,
    /// RFC 3339 UTC timestamp of the last scheduled run, or `null`.
    pub last_run_at: Option<String>,
    /// True when the scheduler heartbeat is overdue.
    pub stale: bool,
}

/// Security posture embedded inside [`StatusData`].
///
/// Exposes only boolean opt-in status and store permission mode, never secret values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "rmcp::schemars")]
pub struct SecurityStatusDto {
    /// Whether opt-in credential snapshots are enabled.
    pub include_credentials: bool,
    /// RFC 3339 UTC timestamp when opt-in was enabled, or `null` when disabled.
    pub include_credentials_enabled_at: Option<String>,
    /// POSIX octal mode (e.g. `0700`), `user-sid-dacl`, or `unknown`.
    pub store_mode: String,
}

/// Payload for `bak_status` matching `schemas/v1/status.schema.json#/$defs/data`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "rmcp::schemars")]
pub struct StatusData {
    /// Overall tracked configuration state.
    pub state: StatusStateDto,
    /// Identifiers of tracked AI coding agents.
    pub tracked_agents: Vec<String>,
    /// Count of drifted files compared with the latest snapshot.
    pub drifted_count: u64,
    /// Most recent snapshot metadata, or `null` if no snapshots exist.
    pub last_snapshot: Option<LastSnapshotDto>,
    /// Scheduler status.
    pub scheduler: SchedulerStatusDto,
    /// Credential opt-in and store permission posture.
    pub security: SecurityStatusDto,
}

/// Payload for `bak_snap` matching `schemas/v1/snap.schema.json#/$defs/data`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "rmcp::schemars")]
pub struct SnapData {
    /// True when a new snapshot manifest was appended; false when unchanged/debounced.
    pub created: bool,
    /// Trigger reason recorded for the snapshot check.
    pub reason: SnapshotReasonDto,
    /// Newly created snapshot ID, or latest unchanged ID (`null` when store is empty).
    pub snapshot_id: Option<String>,
    /// True only when opt-in is enabled and at least one credential file was captured.
    pub contains_credentials: bool,
    /// Count of files skipped by policy, Tier-0 exclusions, or stock symlink rules.
    pub skipped_count: u64,
    /// Compressed CAS blob bytes written for this snapshot (0 when `created` is false).
    pub dedup_bytes: u64,
}

/// Single snapshot summary inside [`ListData`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "rmcp::schemars")]
pub struct SnapshotSummaryDto {
    /// Snapshot ID (`snap_<YYYYMMDDTHHMMSSZ>_<hash8>`).
    pub id: String,
    /// RFC 3339 UTC timestamp.
    pub created_at: String,
    /// Snapshot trigger reason.
    pub reason: SnapshotReasonDto,
    /// Optional human label attached at snapshot time.
    pub label: Option<String>,
    /// Agent identifiers represented in this snapshot.
    pub agents: Vec<String>,
    /// Number of tracked entries recorded.
    pub file_count: u64,
    /// Deduplicated compressed bytes stored.
    pub dedup_bytes: u64,
    /// Whether this snapshot contains credential-flagged files.
    pub contains_credentials: bool,
    /// Whether this snapshot contains rotating OAuth/session auth files.
    pub contains_rotating_auth: bool,
}

/// Payload for `bak_list` matching `schemas/v1/list.schema.json#/$defs/data`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "rmcp::schemars")]
pub struct ListData {
    /// Effective page bound applied (`1..=50` for MCP).
    pub limit: u32,
    /// Opaque pagination cursor for the next page, or `null` when exhausted.
    pub next_cursor: Option<String>,
    /// Newest-first snapshot metadata summaries.
    pub snapshots: Vec<SnapshotSummaryDto>,
}

/// File diff status matching `diffStatus` in `schemas/v1/diff.schema.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(crate = "rmcp::schemars")]
pub enum DiffStatusDto {
    /// Entry exists only in the target snapshot or live state.
    Added,
    /// Entry was removed compared with the baseline snapshot.
    Removed,
    /// Entry content or metadata changed.
    Modified,
    /// Entry switched between regular file and symlink.
    TypeChanged,
    /// Entry was omitted by credential policy.
    SkippedCredential,
    /// Entry is unchanged.
    Unchanged,
}

/// Single file diff entry inside [`DiffData`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "rmcp::schemars")]
pub struct FileDiffDto {
    /// Canonical forward-slash relative path without home directory prefixes.
    pub path: String,
    /// Owning agent identifier, or `null` if unknown.
    pub agent: Option<String>,
    /// Diff classification.
    pub status: DiffStatusDto,
    /// True when the entry is binary (hunk omitted).
    pub binary: bool,
    /// True when content was redacted due to credential policy.
    pub redacted: bool,
    /// File byte length when available.
    pub size_bytes: Option<u64>,
    /// Lowercase hex SHA-256 prefix (cleared for redacted entries in MCP output).
    pub sha256_prefix: Option<String>,
    /// Unified diff text, redaction marker, or `null` for stat-only/binary/unchanged entries.
    pub hunk: Option<String>,
    /// Count of added lines (0 when redacted).
    pub lines_added: u64,
    /// Count of removed lines (0 when redacted).
    pub lines_removed: u64,
}

/// Payload for `bak_diff` matching `schemas/v1/diff.schema.json#/$defs/data`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "rmcp::schemars")]
pub struct DiffData {
    /// Baseline snapshot ref (`live`, snapshot ID, or `null` when store is empty).
    pub from: Option<String>,
    /// Target snapshot ref (`live` or snapshot ID).
    pub to: String,
    /// True when only metadata statistics were requested.
    pub stat_only: bool,
    /// Effective per-file line limit (`1..=200`).
    pub max_lines: u32,
    /// True when any hunk was clipped by line or 64 KiB payload limits.
    pub truncated: bool,
    /// Per-file diff entries.
    pub files: Vec<FileDiffDto>,
}

/// Restore operation phase matching `schemas/v1/restore.schema.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(crate = "rmcp::schemars")]
pub enum RestorePhaseDto {
    /// Read-only dry-run preview emitting a `confirm_token`.
    Preview,
    /// Applied restore after creating a mandatory `pre-restore` safety snapshot.
    Applied,
}

/// Per-file restore plan action matching `schemas/v1/restore.schema.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(crate = "rmcp::schemars")]
pub enum RestoreActionDto {
    /// Restore file content from the target snapshot.
    Restore,
    /// Delete a file created after the target snapshot.
    Delete,
    /// Re-create a file missing on live disk.
    Create,
    /// Skip a credential-flagged file under active policy.
    SkipCredential,
    /// Leave an unchanged file untouched.
    Unchanged,
}

/// Single file entry inside [`RestoreData`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "rmcp::schemars")]
pub struct RestoreFileDto {
    /// Canonical forward-slash relative path.
    pub path: String,
    /// Planned or applied restore action.
    pub action: RestoreActionDto,
    /// Whether the entry is credential-flagged.
    pub is_credential: bool,
}

/// Payload for `bak_restore_preview` and `bak_restore` matching `schemas/v1/restore.schema.json#/$defs/data`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "rmcp::schemars")]
pub struct RestoreData {
    /// Preview or applied phase.
    pub phase: RestorePhaseDto,
    /// Target snapshot ID being previewed or restored.
    pub target_snapshot_id: String,
    /// 15-minute TTL confirmation token emitted only in preview phase.
    pub confirm_token: Option<String>,
    /// RFC 3339 UTC expiry timestamp of `confirm_token` in preview phase.
    pub expires_at: Option<String>,
    /// Mandatory `pre-restore` safety snapshot ID created in applied phase.
    pub safety_snapshot_id: Option<String>,
    /// Number of files restored (0 in preview phase).
    pub restored_count: u64,
    /// Number of credential-flagged files skipped.
    pub skipped_credential_count: u64,
    /// Planned or applied file entries (metadata only, zero secret contents).
    pub files: Vec<RestoreFileDto>,
    /// Non-fatal policy or safety warnings.
    pub warnings: Vec<String>,
}
