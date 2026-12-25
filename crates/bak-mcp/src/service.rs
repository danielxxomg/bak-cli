//! Synchronous composition-root boundary between `bak-mcp` and `bak-cli`.

use bak_core::{CanonicalRelPath, SnapshotId};

use crate::dto::{DiffData, ListData, RestoreData, SnapData, StatusData};
use crate::error::ServiceError;

/// Runtime configuration for the `bak mcp` stdio server.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct McpConfig {
    /// Whether the destructive `bak_restore` tool is advertised and permitted.
    ///
    /// Defaults to `false` (fail-closed). Even when `true`, every restore call
    /// still requires a valid `confirm_token` from `bak_restore_preview`.
    pub allow_restore: bool,
}

/// Validated diff endpoint reference (`live` or a canonical [`SnapshotId`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotRef {
    /// Current live configuration files on disk.
    Live,
    /// Immutable snapshot manifest identifier.
    Snapshot(SnapshotId),
}

impl SnapshotRef {
    /// Formats the reference as its wire/v1 string representation.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Live => "live",
            Self::Snapshot(id) => id.as_str(),
        }
    }
}

/// Validated request passed to [`BakService::list`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListRequest {
    /// Effective page size already clamped to `1..=50`.
    pub limit: u32,
    /// Optional opaque pagination cursor.
    pub cursor: Option<String>,
    /// Optional agent identifier filter.
    pub agent: Option<String>,
}

/// Validated request passed to [`BakService::diff`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffRequest {
    /// Baseline snapshot ref (`None` selects the latest snapshot).
    pub from: Option<SnapshotRef>,
    /// Target snapshot ref (defaults to [`SnapshotRef::Live`]).
    pub to: SnapshotRef,
    /// Optional relative path filter.
    pub path: Option<CanonicalRelPath>,
    /// When true, return file statistics only without diff hunks.
    pub stat_only: bool,
    /// Per-file line cap already clamped to `1..=200`.
    pub max_lines: u32,
}

/// Validated request passed to [`BakService::snap`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapRequest {
    /// Optional human-readable label (1..=128 chars, no control chars).
    pub label: Option<String>,
    /// Always `true` when dispatched from `bak-mcp` (idempotent checkpointing).
    pub if_changed: bool,
}

/// Validated request passed to [`BakService::restore_preview`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePreviewRequest {
    /// Optional target snapshot ID (`None` selects the latest snapshot).
    pub snapshot_id: Option<SnapshotId>,
    /// Optional subset of canonical relative paths to preview.
    pub paths: Option<Vec<CanonicalRelPath>>,
}

/// Validated request passed to [`BakService::restore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreRequest {
    /// Optional target snapshot ID (`None` selects the latest snapshot).
    pub snapshot_id: Option<SnapshotId>,
    /// Optional subset of canonical relative paths to restore.
    pub paths: Option<Vec<CanonicalRelPath>>,
    /// Confirmation token already validated against `^ctok_[0-9a-f]{16}$`.
    pub confirm_token: String,
}

/// Synchronous application-service boundary bridged via `tokio::task::spawn_blocking`.
///
/// `bak-cli` implements this trait using `bak-cas` and `bak-os` so `bak-mcp` stays
/// strictly decoupled from filesystem I/O, CAS storage, schedulers, and crypto.
pub trait BakService: Send + Sync + 'static {
    /// Returns repository health, drift count, scheduler posture, and boolean credential opt-in.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] when status inspection fails.
    fn status(&self) -> Result<StatusData, ServiceError>;

    /// Returns a bounded, newest-first page of snapshot metadata summaries.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] when snapshot history cannot be read or `cursor` is invalid.
    fn list(&self, req: ListRequest) -> Result<ListData, ServiceError>;

    /// Computes a bounded diff between two snapshot references.
    ///
    /// `bak-mcp` unconditionally redacts credential-flagged entries even if a service
    /// implementation ever returns hunks for them.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] when snapshot lookup or diff computation fails.
    fn diff(&self, req: DiffRequest) -> Result<DiffData, ServiceError>;

    /// Creates an idempotent local snapshot using `--if-changed` semantics.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] when snapshotting fails or the CAS lock is busy.
    fn snap(&self, req: SnapRequest) -> Result<SnapData, ServiceError>;

    /// Computes a dry-run restore preview and mints a short-lived `confirm_token`.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] when the target snapshot cannot be read or previewed.
    fn restore_preview(&self, req: RestorePreviewRequest) -> Result<RestoreData, ServiceError>;

    /// Applies a previously previewed restore after verifying `confirm_token` and live state.
    ///
    /// `bak-mcp` invokes this method only when [`McpConfig::allow_restore`] is `true`.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] on token expiry/mismatch, drift conflict, or restore failure.
    fn restore(&self, req: RestoreRequest) -> Result<RestoreData, ServiceError>;
}
