//! `wire/v1` response envelopes, canonical error codes, and JSON payloads
//! matching `schemas/v1/*.schema.json`.

use std::process::ExitCode;

use bak_core::{CoreError, ExportError, ImportError, RestoreError, SchedulerError, SnapshotReason};
use serde::Serialize;

/// Frozen `wire/v1` schema version.
pub(crate) const SCHEMA_VERSION: u32 = 1;

/// CLI redaction marker mandated by `schemas/v1/diff.schema.json`.
pub(crate) const CLI_REDACTED_MARKER: &str = "[REDACTED: credential file]";

/// Canonical exit codes and machine-readable error codes matching `schemas/v1/error.schema.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum ErrorCode {
    /// Live config changed after preview (exit `3`).
    DriftConflict,
    /// Confirmation token expired, missing, or mismatched (exit `3`).
    TokenExpired,
    /// Credential opt-in/confirmation missing or `--show-secrets` blocked (exit `4`).
    CredentialPolicyBlocked,
    /// Mandatory encryption missing or `--plain-dir` forbidden (exit `4`).
    EncryptionRequired,
    /// Invalid CLI usage, path traversal, bad slug/config, or hook block (exit `2`).
    ValidationError,
    /// Filesystem or atomic replace failure (exit `1`).
    IoError,
    /// Missing blob, digest mismatch, or malformed manifest (exit `1`).
    CasCorrupt,
    /// CAS write lock held by another process (exit `1`).
    LockBusy,
    /// Store missing/unwritable or native OS scheduler unavailable (exit `5`).
    EnvMissing,
    /// Operation unsupported on this OS or disabled in current mode (exit `1`).
    UnsupportedOperation,
    /// Secret scanner detected secret material in a plain-dir/clean export (exit `4`).
    ScanFoundSecrets,
}

impl ErrorCode {
    /// Returns the canonical process exit code for this error code.
    #[must_use]
    pub(crate) const fn exit_code(self) -> u8 {
        match self {
            Self::ValidationError => 2,
            Self::DriftConflict | Self::TokenExpired => 3,
            Self::CredentialPolicyBlocked | Self::EncryptionRequired | Self::ScanFoundSecrets => 4,
            Self::EnvMissing => 5,
            Self::IoError | Self::CasCorrupt | Self::LockBusy | Self::UnsupportedOperation => 1,
        }
    }
}

/// Structured error body emitted inside `envelope.error`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ErrorBody {
    /// Stable machine-readable error code.
    pub(crate) code: ErrorCode,
    /// Lowercase contextual error message free of secrets, tokens, and home paths.
    pub(crate) message: String,
    /// True when retrying after refreshing state or waiting may succeed.
    pub(crate) retryable: bool,
    /// Optional actionable hint.
    pub(crate) hint: Option<String>,
}

/// Top-level `bak --json` stdout envelope matching `schemas/v1/envelope.schema.json`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Envelope<T: Serialize> {
    /// Frozen wire schema version (`1`).
    pub(crate) schema_version: u32,
    /// `true` on success, `false` when `error` is populated.
    pub(crate) ok: bool,
    /// Top-level command name.
    pub(crate) command: &'static str,
    /// Command-specific payload when `ok` is `true`; `null` when `false`.
    pub(crate) data: Option<T>,
    /// Non-fatal warnings emitted during command execution.
    pub(crate) warnings: Vec<String>,
    /// Structured error object when `ok` is `false`; `null` when `true`.
    pub(crate) error: Option<ErrorBody>,
}

impl<T: Serialize> Envelope<T> {
    /// Constructs a successful `wire/v1` envelope.
    #[must_use]
    pub(crate) const fn ok(command: &'static str, data: T, warnings: Vec<String>) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            ok: true,
            command,
            data: Some(data),
            warnings,
            error: None,
        }
    }
}

impl Envelope<()> {
    /// Constructs an error `wire/v1` envelope.
    #[must_use]
    pub(crate) const fn err(
        command: &'static str,
        error: ErrorBody,
        warnings: Vec<String>,
    ) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            ok: false,
            command,
            data: None,
            warnings,
            error: Some(error),
        }
    }
}

/// Typed CLI failure carrying its canonical `wire/v1` code, message, retryability, and hint.
#[derive(Debug, Clone)]
pub(crate) struct CliError {
    /// Canonical wire error code.
    pub(crate) code: ErrorCode,
    /// Lowercase redacted contextual error message.
    pub(crate) message: String,
    /// Whether callers can safely retry after refreshing state.
    pub(crate) retryable: bool,
    /// Optional remediation hint.
    pub(crate) hint: Option<String>,
}

impl CliError {
    /// Builds a structured [`CliError`].
    #[must_use]
    pub(crate) fn new(
        code: ErrorCode,
        message: impl Into<String>,
        retryable: bool,
        hint: Option<String>,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            retryable,
            hint,
        }
    }

    /// Creates a `VALIDATION_ERROR` (exit `2`).
    #[must_use]
    pub(crate) fn validation(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::ValidationError, message, false, None)
    }

    /// Creates a `VALIDATION_ERROR` (exit `2`) with an actionable remediation hint.
    #[must_use]
    pub(crate) fn validation_with_hint(
        message: impl Into<String>,
        hint: impl Into<String>,
    ) -> Self {
        Self::new(
            ErrorCode::ValidationError,
            message,
            false,
            Some(hint.into()),
        )
    }

    /// Creates a `CREDENTIAL_POLICY_BLOCKED` error (exit `4`).
    #[must_use]
    pub(crate) fn credential_blocked(message: impl Into<String>, hint: Option<String>) -> Self {
        Self::new(ErrorCode::CredentialPolicyBlocked, message, false, hint)
    }

    /// Creates an `ENCRYPTION_REQUIRED` error (exit `4`).
    #[must_use]
    pub(crate) fn encryption_required(message: impl Into<String>, hint: Option<String>) -> Self {
        Self::new(ErrorCode::EncryptionRequired, message, false, hint)
    }

    /// Creates a `SCAN_FOUND_SECRETS` error (exit `4`).
    #[must_use]
    pub(crate) fn scan_found_secrets(message: impl Into<String>) -> Self {
        Self::new(
            ErrorCode::ScanFoundSecrets,
            message,
            false,
            Some(
                "remove inline secrets or export encrypted with --recipient or --passphrase-stdin"
                    .to_owned(),
            ),
        )
    }

    /// Creates a retryable `DRIFT_CONFLICT` error (exit `3`).
    #[must_use]
    pub(crate) fn drift_conflict(message: impl Into<String>) -> Self {
        Self::new(
            ErrorCode::DriftConflict,
            message,
            true,
            Some(
                "re-run restore --dry-run to review the new diff and obtain a fresh confirm_token"
                    .to_owned(),
            ),
        )
    }

    /// Creates a retryable `TOKEN_EXPIRED` error (exit `3`).
    #[must_use]
    pub(crate) fn token_expired(message: impl Into<String>) -> Self {
        Self::new(
            ErrorCode::TokenExpired,
            message,
            true,
            Some("re-run --dry-run to obtain a fresh confirm_token".to_owned()),
        )
    }

    /// Creates an `ENV_MISSING` error (exit `5`).
    #[must_use]
    pub(crate) fn env_missing(message: impl Into<String>, hint: Option<String>) -> Self {
        Self::new(ErrorCode::EnvMissing, message, false, hint)
    }

    /// Converts this error into its `wire/v1` body.
    #[must_use]
    pub(crate) fn to_body(&self) -> ErrorBody {
        ErrorBody {
            code: self.code,
            message: self.message.clone(),
            retryable: self.retryable,
            hint: self.hint.clone(),
        }
    }

    /// Returns the canonical process [`ExitCode`].
    pub(crate) fn exit_code(&self) -> ExitCode {
        ExitCode::from(self.code.exit_code())
    }
}

impl From<bak_cas::CasError> for CliError {
    fn from(err: bak_cas::CasError) -> Self {
        match err {
            bak_cas::CasError::Core(core) => Self::from(core),
            bak_cas::CasError::Fs(fs) => map_fs_error(&fs),
            bak_cas::CasError::Cipher(cipher) => Self::new(
                ErrorCode::CredentialPolicyBlocked,
                cipher.to_string(),
                false,
                None,
            ),
            bak_cas::CasError::StoreLocked => Self::new(
                ErrorCode::LockBusy,
                err.to_string(),
                true,
                Some("retry after the active snapshot operation completes".to_owned()),
            ),
            bak_cas::CasError::SnapshotNotFound => Self::new(
                ErrorCode::EnvMissing,
                err.to_string(),
                false,
                Some("run `bak list` to view available snapshot IDs".to_owned()),
            ),
            bak_cas::CasError::NoPreRestoreSnapshot => Self::new(
                ErrorCode::EnvMissing,
                err.to_string(),
                false,
                Some("run `bak restore` first to create a pre-restore safety snapshot".to_owned()),
            ),
            bak_cas::CasError::IntegrityMismatch { .. }
            | bak_cas::CasError::BlobTooLarge { .. }
            | bak_cas::CasError::Decompression { .. }
            | bak_cas::CasError::ManifestFormat { .. }
            | bak_cas::CasError::UnsupportedManifestVersion { .. }
            | bak_cas::CasError::CorruptManifests { .. }
            | bak_cas::CasError::MissingBlobDigest
            | bak_cas::CasError::BundleFormat { .. }
            | bak_cas::CasError::UnsupportedBundleVersion { .. }
            | bak_cas::CasError::BundleHeaderTooLarge { .. }
            | bak_cas::CasError::BundleIntegrityMismatch { .. } => {
                Self::new(ErrorCode::CasCorrupt, err.to_string(), false, None)
            }
            bak_cas::CasError::Toml { .. }
            | bak_cas::CasError::TimestampOutOfRange { .. }
            | bak_cas::CasError::BundleTooLarge { .. }
            | bak_cas::CasError::InvalidCursor => Self::validation(err.to_string()),
            bak_cas::CasError::Compression { .. }
            | bak_cas::CasError::Json { .. }
            | bak_cas::CasError::ApplyFailedRolledBack { .. }
            | bak_cas::CasError::RollbackFailed { .. }
            | bak_cas::CasError::InvalidState { .. } => {
                Self::new(ErrorCode::IoError, err.to_string(), false, None)
            }
        }
    }
}

impl From<CoreError> for CliError {
    fn from(err: CoreError) -> Self {
        match err {
            CoreError::Restore(RestoreError::DriftConflict) => {
                Self::drift_conflict(err.to_string())
            }
            CoreError::Restore(RestoreError::TokenExpired | RestoreError::TokenMismatch) => {
                Self::token_expired(err.to_string())
            }
            CoreError::Restore(RestoreError::ExcludedTarget)
            | CoreError::Import(ImportError::AlwaysExcludedEntry) => Self::credential_blocked(
                err.to_string(),
                Some(
                    "tier-0 sensitive paths are always excluded and cannot be restored or imported"
                        .to_owned(),
                ),
            ),
            CoreError::Export(ExportError::CredentialsNotConfirmed) => Self::credential_blocked(
                err.to_string(),
                Some(
                    "pass both --include-credentials and --confirm-credentials with age encryption"
                        .to_owned(),
                ),
            ),
            CoreError::Export(ExportError::SecretsDetected { .. }) => {
                Self::scan_found_secrets(err.to_string())
            }
            CoreError::Import(ImportError::CredentialsRequireOptIn) => Self::credential_blocked(
                err.to_string(),
                Some(
                    "pass --include-credentials explicitly to import credential entries".to_owned(),
                ),
            ),
            CoreError::Fs(fs) => map_fs_error(&fs),
            CoreError::Scheduler(SchedulerError::Unsupported | SchedulerError::Backend { .. }) => {
                Self::env_missing(
                    err.to_string(),
                    Some(
                        "verify the native OS scheduler service is available for this user session"
                            .to_owned(),
                    ),
                )
            }
            CoreError::Scheduler(SchedulerError::InvalidExecutablePath) => {
                Self::validation(err.to_string())
            }
            CoreError::Cipher(cipher) => Self::new(
                ErrorCode::CredentialPolicyBlocked,
                cipher.to_string(),
                false,
                None,
            ),
            CoreError::Path(_)
            | CoreError::Slug(_)
            | CoreError::SnapshotId(_)
            | CoreError::Digest(_)
            | CoreError::Config(_)
            | CoreError::Restore(_)
            | CoreError::Import(_) => Self::validation(err.to_string()),
        }
    }
}

impl From<bak_core::FsError> for CliError {
    fn from(err: bak_core::FsError) -> Self {
        map_fs_error(&err)
    }
}

impl From<bak_os::TtyError> for CliError {
    fn from(err: bak_os::TtyError) -> Self {
        match err {
            bak_os::TtyError::NotATerminal => Self::validation_with_hint(
                err.to_string(),
                "use --passphrase-stdin when running without an interactive terminal",
            ),
            bak_os::TtyError::EmptyPassphrase
            | bak_os::TtyError::TooLong { .. }
            | bak_os::TtyError::Mismatch => Self::validation(err.to_string()),
            bak_os::TtyError::Io { .. } => {
                Self::new(ErrorCode::IoError, err.to_string(), false, None)
            }
        }
    }
}

fn map_fs_error(err: &bak_core::FsError) -> CliError {
    match err {
        bak_core::FsError::WouldBlock => CliError::new(
            ErrorCode::LockBusy,
            err.to_string(),
            true,
            Some("retry after the active snapshot operation completes".to_owned()),
        ),
        bak_core::FsError::Unsupported => CliError::new(
            ErrorCode::UnsupportedOperation,
            err.to_string(),
            false,
            None,
        ),
        bak_core::FsError::NotFound
        | bak_core::FsError::PermissionDenied
        | bak_core::FsError::SymlinkRefused
        | bak_core::FsError::Io { .. } => {
            CliError::new(ErrorCode::IoError, err.to_string(), false, None)
        }
    }
}

/// Wire snapshot trigger reason matching `schemas/v1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum WireReason {
    /// Explicit manual snapshot.
    Manual,
    /// Native OS scheduler snapshot.
    Scheduled,
    /// Synchronous agent hook snapshot.
    Hook,
    /// Safety snapshot captured before restore.
    PreRestore,
    /// Safety snapshot captured before export.
    PreExport,
}

impl From<SnapshotReason> for WireReason {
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

/// Overall repository state matching `schemas/v1/status.schema.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WireStatusState {
    /// Live config matches the latest snapshot.
    Clean,
    /// Live config differs from the latest snapshot.
    Drifted,
    /// No snapshots exist yet.
    Uninitialized,
    /// Store or scheduler requires attention.
    Degraded,
}

/// Native OS scheduler backend matching `schemas/v1/status.schema.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum WireSchedulerBackend {
    /// Linux `systemd --user`.
    SystemdUser,
    /// macOS `launchd`.
    Launchd,
    /// Windows Task Scheduler.
    TaskScheduler,
    /// No native scheduler installed/detected.
    None,
}

/// Summary of the most recent snapshot for `status`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct LastSnapshotWire {
    /// Snapshot ID.
    pub(crate) id: String,
    /// RFC 3339 UTC timestamp.
    pub(crate) created_at: String,
    /// Trigger reason.
    pub(crate) reason: WireReason,
    /// Entry count in manifest.
    pub(crate) file_count: u64,
    /// Total uncompressed or deduped bytes summary.
    pub(crate) dedup_bytes: u64,
    /// Whether credential-flagged files were captured.
    pub(crate) contains_credentials: bool,
}

/// Scheduler health summary for `status`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct SchedulerWire {
    /// Whether the managed scheduler unit is installed.
    pub(crate) installed: bool,
    /// Platform scheduler backend.
    pub(crate) backend: WireSchedulerBackend,
    /// Configured run interval in seconds, or `null`.
    pub(crate) interval_seconds: Option<u64>,
    /// RFC 3339 UTC timestamp of the last scheduled run, or `null`.
    pub(crate) last_run_at: Option<String>,
    /// True when the heartbeat is overdue.
    pub(crate) stale: bool,
}

/// Security posture summary for `status`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct SecurityWire {
    /// Effective credential opt-in switch.
    pub(crate) include_credentials: bool,
    /// RFC 3339 UTC timestamp when opt-in was enabled (non-null iff enabled).
    pub(crate) include_credentials_enabled_at: Option<String>,
    /// POSIX octal mode (e.g. `0700`), `user-sid-dacl`, `dacl-present-unverified`, or `unknown`.
    pub(crate) store_mode: String,
}

/// Payload for `bak status --json`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct StatusData {
    /// Repository state (`clean`, `drifted`, `uninitialized`, `degraded`).
    pub(crate) state: WireStatusState,
    /// Unique sorted IDs of detected/tracked agents.
    pub(crate) tracked_agents: Vec<String>,
    /// Count of drifted files compared with the latest snapshot.
    pub(crate) drifted_count: u64,
    /// Latest snapshot metadata, or `null`.
    pub(crate) last_snapshot: Option<LastSnapshotWire>,
    /// Native OS scheduler posture.
    pub(crate) scheduler: SchedulerWire,
    /// Credential opt-in and store mode posture.
    pub(crate) security: SecurityWire,
}

/// Payload for `bak snap --json`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct SnapData {
    /// True when a new manifest was written.
    pub(crate) created: bool,
    /// Snapshot trigger reason.
    pub(crate) reason: WireReason,
    /// Created snapshot ID, or latest unchanged snapshot ID (`null` when store is empty).
    pub(crate) snapshot_id: Option<String>,
    /// True only when opt-in is enabled and at least one credential file was captured.
    pub(crate) contains_credentials: bool,
    /// Count of entries skipped by policy or debounce.
    pub(crate) skipped_count: u64,
    /// Newly written compressed CAS bytes (0 when `created` is `false`).
    pub(crate) dedup_bytes: u64,
}

/// Single snapshot metadata summary for `list`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct SnapshotSummaryWire {
    /// Snapshot ID.
    pub(crate) id: String,
    /// RFC 3339 UTC timestamp.
    pub(crate) created_at: String,
    /// Trigger reason.
    pub(crate) reason: WireReason,
    /// Optional human label.
    pub(crate) label: Option<String>,
    /// Unique sorted agent IDs present in this snapshot.
    pub(crate) agents: Vec<String>,
    /// Entry count.
    pub(crate) file_count: u64,
    /// Summed file bytes (metadata indicator).
    pub(crate) dedup_bytes: u64,
    /// Whether credential-flagged files are present.
    pub(crate) contains_credentials: bool,
    /// Whether rotating auth files are present.
    pub(crate) contains_rotating_auth: bool,
}

/// Payload for `bak list --json`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ListData {
    /// Effective page bound (`1..=200`).
    pub(crate) limit: u32,
    /// Opaque pagination cursor, or `null`.
    pub(crate) next_cursor: Option<String>,
    /// Newest-first snapshot metadata summaries.
    pub(crate) snapshots: Vec<SnapshotSummaryWire>,
}

/// File diff status matching `schemas/v1/diff.schema.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WireDiffStatus {
    /// Entry added.
    Added,
    /// Entry removed.
    Removed,
    /// Entry modified.
    Modified,
    /// Entry switched between file and symlink.
    TypeChanged,
    /// Entry redacted/omitted by credential policy.
    SkippedCredential,
    /// Entry unchanged.
    Unchanged,
}

/// Single file diff entry matching `schemas/v1/diff.schema.json`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct FileDiffWire {
    /// Canonical relative path.
    pub(crate) path: String,
    /// Owning agent ID, or `null`.
    pub(crate) agent: Option<String>,
    /// Diff classification.
    pub(crate) status: WireDiffStatus,
    /// True for binary content.
    pub(crate) binary: bool,
    /// True when content was suppressed by credential/secret policy.
    pub(crate) redacted: bool,
    /// Byte length (`null` when redacted).
    pub(crate) size_bytes: Option<u64>,
    /// Short lowercase SHA-256 hex prefix (`null` when redacted).
    pub(crate) sha256_prefix: Option<String>,
    /// Unified diff text, redaction marker, or `null`.
    pub(crate) hunk: Option<String>,
    /// Added line count.
    pub(crate) lines_added: u64,
    /// Removed line count.
    pub(crate) lines_removed: u64,
}

/// Payload for `bak diff --json`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct DiffData {
    /// Baseline snapshot ID, `live`, or `null` when store is empty.
    pub(crate) from: Option<String>,
    /// Target snapshot ID or `live`.
    pub(crate) to: String,
    /// True when `--stat` was requested.
    pub(crate) stat_only: bool,
    /// Effective per-file line limit (`1..=200`).
    pub(crate) max_lines: u32,
    /// True when hunks were truncated by line or 64 KiB payload caps.
    pub(crate) truncated: bool,
    /// Per-file diff entries.
    pub(crate) files: Vec<FileDiffWire>,
}

/// Restore phase matching `schemas/v1/restore.schema.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WireRestorePhase {
    /// Dry-run preview emitting `confirm_token`.
    Preview,
    /// Applied restore after mandatory `pre-restore` safety snapshot.
    Applied,
}

/// Per-file restore action matching `schemas/v1/restore.schema.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WireRestoreAction {
    /// Replace an existing live entry.
    Restore,
    /// Remove a live entry created after the target snapshot.
    Delete,
    /// Recreate a missing live entry.
    Create,
    /// Skip a credential-flagged entry under active policy.
    SkipCredential,
    /// Live entry already matches target.
    Unchanged,
}

/// Single file entry inside [`RestoreData`].
#[derive(Debug, Clone, Serialize)]
pub(crate) struct RestoreFileWire {
    /// Canonical relative path.
    pub(crate) path: String,
    /// Planned or applied action.
    pub(crate) action: WireRestoreAction,
    /// Whether entry is credential-flagged.
    pub(crate) is_credential: bool,
}

/// Payload for `bak restore --json` and `bak undo --json`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct RestoreData {
    /// Preview or applied phase.
    pub(crate) phase: WireRestorePhase,
    /// Target snapshot ID.
    pub(crate) target_snapshot_id: String,
    /// Confirmation token emitted only in preview phase.
    pub(crate) confirm_token: Option<String>,
    /// UTC expiry timestamp emitted only in preview phase.
    pub(crate) expires_at: Option<String>,
    /// Pre-restore safety snapshot ID emitted only in applied phase.
    pub(crate) safety_snapshot_id: Option<String>,
    /// Number of entries actually written/applied (`0` in preview phase; unchanged regular files are skipped and not counted).
    ///
    /// Note: a separate `unchanged_count` JSON field is intentionally deferred past `wire/v1`
    /// because `schemas/v1/restore.schema.json` sets `additionalProperties: false` and
    /// `bak-vscode` validates exact keys.
    pub(crate) restored_count: u64,
    /// Number of credential-flagged entries skipped.
    pub(crate) skipped_credential_count: u64,
    /// Per-file entries.
    pub(crate) files: Vec<RestoreFileWire>,
    /// Non-fatal warnings.
    pub(crate) warnings: Vec<String>,
}

/// Single file entry inside [`ImportData`] (dedicated type so `RestoreData` stays frozen for `wire/v1` exact-key clients).
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ImportFileWire {
    /// Canonical relative path.
    pub(crate) path: String,
    /// Planned or applied action.
    pub(crate) action: WireRestoreAction,
    /// Whether entry is credential-flagged.
    pub(crate) is_credential: bool,
    /// Redacted placeholder target (`{{HOME}}/...`, `{{CONFIG}}/...`, `{{DATA}}/...`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mapped_target: Option<String>,
}

/// Payload for `bak import --json` (keeps `bak restore` / `bak undo` JSON keys 100% untouched).
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ImportData {
    /// Preview or applied phase.
    pub(crate) phase: WireRestorePhase,
    /// Target snapshot ID from the bundle header.
    pub(crate) target_snapshot_id: String,
    /// Confirmation token emitted only in preview phase.
    pub(crate) confirm_token: Option<String>,
    /// UTC expiry timestamp emitted only in preview phase.
    pub(crate) expires_at: Option<String>,
    /// Pre-restore safety snapshot ID emitted only in applied phase.
    pub(crate) safety_snapshot_id: Option<String>,
    /// Number of entries actually written/applied (`0` in preview phase).
    pub(crate) restored_count: u64,
    /// Number of credential-flagged entries skipped.
    pub(crate) skipped_credential_count: u64,
    /// Per-file entries with optional placeholder remap targets.
    pub(crate) files: Vec<ImportFileWire>,
    /// Non-fatal warnings.
    pub(crate) warnings: Vec<String>,
    /// Source OS platform recorded in the bundle header, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source_platform: Option<String>,
    /// Destination OS platform receiving the import.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) target_platform: Option<String>,
    /// Agent slugs selected via `--agent`, when filtered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) filtered_agents: Option<Vec<String>>,
}

/// Single health check status in `doctor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WireCheckStatus {
    /// Check passed.
    Pass,
    /// Non-fatal warning.
    Warn,
    /// Health check failed.
    Fail,
    /// Check skipped (not applicable).
    Skip,
}

/// Single check object in `bak doctor --json`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct DoctorCheckWire {
    /// Stable lowercase identifier.
    pub(crate) id: String,
    /// Outcome status.
    pub(crate) status: WireCheckStatus,
    /// Concise contextual message.
    pub(crate) message: String,
    /// Optional remediation hint.
    pub(crate) hint: Option<String>,
}

/// Omarchy exclusion report in `bak doctor --json`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct OmarchyExclusionsWire {
    /// Whether Omarchy config or stock symlinks were detected.
    pub(crate) detected: bool,
    /// Count of stock Omarchy symlinks skipped.
    pub(crate) skipped_symlink_count: u64,
    /// True when Tier-0 account stores are hard-excluded unconditionally.
    pub(crate) account_store_excluded: bool,
    /// Active exclusion rules.
    pub(crate) rules: Vec<String>,
}

/// Dangling symlink record in `bak doctor --json`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct BrokenSymlinkWire {
    /// Canonical relative path of the dangling symlink.
    pub(crate) path: String,
    /// Owning agent ID, or `null`.
    pub(crate) agent: Option<String>,
    /// Redacted explanation.
    pub(crate) reason: String,
}

/// Payload for `bak doctor --json`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct DoctorData {
    /// True when zero checks failed.
    pub(crate) healthy: bool,
    /// Individual health checks.
    pub(crate) checks: Vec<DoctorCheckWire>,
    /// True when legacy v1 `bak/config.json` was detected (never mutated).
    pub(crate) v1_detected_read_only: bool,
    /// Omarchy stock symlink and Tier-0 account store exclusions.
    pub(crate) omarchy_exclusions: OmarchyExclusionsWire,
    /// Broken symlinks detected without dereferencing targets.
    pub(crate) broken_symlinks: Vec<BrokenSymlinkWire>,
    /// Effective credential opt-in status.
    pub(crate) include_credentials: bool,
    /// RFC 3339 UTC timestamp when opt-in was enabled (non-null iff enabled).
    pub(crate) include_credentials_enabled_at: Option<String>,
}

/// Payload for `bak export --json`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ExportData {
    /// Export mode (`age` or `plain-dir`).
    pub(crate) mode: &'static str,
    /// Source snapshot ID exported.
    pub(crate) snapshot_id: String,
    /// Whether this was a dry-run validation only.
    pub(crate) dry_run: bool,
    /// Number of entries exported.
    pub(crate) entry_count: u64,
    /// Total plaintext payload bytes.
    pub(crate) plaintext_bytes: u64,
    /// Encrypted ciphertext bytes written (`null` for `plain-dir` or dry-run).
    pub(crate) ciphertext_bytes: Option<u64>,
    /// Whether credential-flagged files are included.
    pub(crate) contains_credentials: bool,
    /// Number of policy-skipped credential files.
    pub(crate) skipped_credential_count: u64,
    /// Immutable bundle basename emitted only when exporting with `--to <dir>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) bundle_filename: Option<String>,
    /// Lowercase hex SHA-256 of ciphertext emitted only when exporting with `--to <dir>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) bundle_sha256: Option<String>,
    /// Whether the `.sha256` sidecar was written (emitted only with `--to <dir>`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) checksum_file_written: Option<bool>,
}

/// Payload for `bak schedule --json`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ScheduleData {
    /// Scheduler action (`install`, `remove`, `status`).
    pub(crate) action: &'static str,
    /// Validated profile slug.
    pub(crate) profile: String,
    /// Platform scheduler backend.
    pub(crate) backend: WireSchedulerBackend,
    /// Whether the timer is currently installed.
    pub(crate) installed: bool,
    /// Whether the timer is enabled.
    pub(crate) enabled: Option<bool>,
    /// Configured run interval in seconds, when known.
    pub(crate) interval_seconds: Option<u64>,
}

/// Payload for `bak hook` status/install `--json`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct HookInfoData {
    /// Action (`install` or `status`).
    pub(crate) action: &'static str,
    /// Active normal debounce window in seconds.
    pub(crate) debounce_seconds: u64,
    /// Active volatile debounce window in seconds (`.claude.json`).
    pub(crate) volatile_debounce_seconds: u64,
    /// Agent hook snippet payloads when `action == "install"`.
    pub(crate) snippets: Vec<HookSnippetWire>,
}

/// Single hook configuration snippet entry.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct HookSnippetWire {
    /// Agent identifier.
    pub(crate) agent: &'static str,
    /// Canonical relative target config path where the snippet belongs.
    pub(crate) target_path: &'static str,
    /// Ready-to-use JSON snippet for the agent's hook config.
    pub(crate) snippet: String,
}

/// Payload for `bak init --json`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct InitData {
    /// True when no store/scheduler mutations occurred.
    pub(crate) dry_run: bool,
    /// Detected agent harness identifiers.
    pub(crate) detected_agents: Vec<String>,
    /// Whether the CAS store directory exists.
    pub(crate) store_ready: bool,
    /// Scheduler outcome (`installed`, `already-installed`, or `skipped`).
    pub(crate) scheduler_action: &'static str,
    /// Read-only hook configuration snippets for detected agents.
    pub(crate) hook_snippets: Vec<HookSnippetWire>,
    /// Read-only MCP client snippet.
    pub(crate) mcp_snippet: String,
    /// Non-fatal warnings surfaced during onboarding.
    pub(crate) warnings: Vec<String>,
}

/// Payload for `bak config --json`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ConfigData {
    /// Action (`show`, `get`, or `set`).
    pub(crate) action: &'static str,
    /// Effective `include_credentials` flag.
    pub(crate) include_credentials: bool,
    /// RFC 3339 UTC timestamp when opt-in was enabled, or `null`.
    pub(crate) include_credentials_enabled_at: Option<String>,
    /// Normal hook debounce interval in seconds.
    pub(crate) debounce_seconds: u64,
    /// Volatile JSON debounce interval in seconds.
    pub(crate) volatile_debounce_seconds: u64,
    /// Cross-OS symlink policy name.
    pub(crate) symlink_policy: String,
    /// Selected key for `get` / `set`.
    pub(crate) key: Option<String>,
    /// Selected value for `get` / `set`.
    pub(crate) value: Option<String>,
}

/// Minimal harness hook response emitted directly to stdout on `pre-edit` / `post-edit`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct HookDecision {
    /// `"allow"` or `"block"`.
    pub(crate) decision: &'static str,
    /// Optional block reason emitted only with `--fail-closed` on failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
}

/// Envelope command result paired with non-fatal warnings.
#[derive(Debug, Clone)]
pub(crate) struct CommandOutput<T> {
    /// Typed response payload.
    pub(crate) data: T,
    /// Non-fatal warnings surfaced in both JSON `warnings[]` and human stderr.
    pub(crate) warnings: Vec<String>,
}

impl<T> CommandOutput<T> {
    /// Wraps `data` with explicit warnings.
    #[must_use]
    pub(crate) const fn with_warnings(data: T, warnings: Vec<String>) -> Self {
        Self { data, warnings }
    }
}
