//! Synchronous application use cases shared by CLI commands and `bak-mcp`.
//!
//! All modules under `ops` take plain request DTOs, an explicit `now_unix: i64`
//! clock timestamp, and injected trait ports (`BundleCipher`, `SafeFs`, `Scheduler`).
//! No `clap` argument types, `AgeCipher::new()`, or hidden clock reads live here.

mod admin;
mod bundle;
mod diff;
mod restore;
mod status;
#[cfg(test)]
mod tests;
mod wire_map;

use bak_cas::{FlatCasStore, sha256_bytes};
use bak_core::{
    BlobDigest, CanonicalRelPath, FsError, SafeFs, ScheduleInterval, SnapshotId, SnapshotReason,
    SymlinkPolicy,
};
use bak_os::OsFs;

use crate::wire::{CliError, CommandOutput, ErrorCode};

pub(crate) use admin::{
    ConfigAction, ConfigInput, HookAgent, HookEventInput, HookInfoInput, ScheduleAction,
    ScheduleInput, build_hook_snippet, use_case_config, use_case_doctor, use_case_hook_event,
    use_case_hook_info, use_case_schedule,
};
pub(crate) use bundle::{ExportInput, ImportInput, use_case_export, use_case_import};
pub(crate) use diff::use_case_diff;
pub(crate) use restore::{
    UndoInput, use_case_restore_confirm, use_case_restore_dry_run, use_case_undo,
};
pub(crate) use status::{use_case_list, use_case_snap, use_case_status};
pub(crate) use wire_map::{
    config_outcome_to_wire, diff_outcome_to_wire, doctor_outcome_to_wire, export_outcome_to_wire,
    hook_decision_to_wire, hook_info_outcome_to_wire, hook_snippet_outcome_to_wire,
    import_outcome_to_wire, list_outcome_to_wire, restore_outcome_to_wire,
    schedule_outcome_to_wire, snap_outcome_to_wire, status_outcome_to_wire,
};

pub(crate) const MAX_HOOK_STDIN_BYTES: usize = 256 * 1024;
pub(crate) const MAX_PASSPHRASE_BYTES: usize = 4096;
pub(crate) const MAX_LIST_LIMIT: u32 = 200;
pub(crate) const MAX_DIFF_LINES: u32 = 200;
pub(crate) const MAX_LABEL_CHARS: usize = 128;
pub(crate) const SCHEDULER_LOCK_REL: &str = "state/store.lock";

/// Delivery-agnostic output pairing a plain outcome value with non-fatal warnings.
#[derive(Debug, Clone)]
pub(crate) struct UseCaseOutput<T> {
    /// Typed plain use-case outcome.
    pub(crate) data: T,
    /// Non-fatal warnings emitted during execution.
    pub(crate) warnings: Vec<String>,
}

impl<T> UseCaseOutput<T> {
    /// Wraps `data` with zero warnings.
    #[must_use]
    const fn new(data: T) -> Self {
        Self {
            data,
            warnings: Vec::new(),
        }
    }

    /// Wraps `data` with explicit warnings.
    #[must_use]
    const fn with_warnings(data: T, warnings: Vec<String>) -> Self {
        Self { data, warnings }
    }

    /// Converts this plain outcome into a CLI wire [`CommandOutput`].
    #[must_use]
    pub(crate) fn into_command_output<U>(self, map: impl FnOnce(T) -> U) -> CommandOutput<U> {
        CommandOutput::with_warnings(map(self.data), self.warnings)
    }
}

/// Delivery-agnostic repository state returned by [`use_case_status`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StatusStateOutcome {
    /// Live config matches the latest snapshot.
    Clean,
    /// Live config differs from the latest snapshot.
    Drifted,
    /// No snapshots exist yet.
    Uninitialized,
    /// Store or scheduler requires attention.
    #[expect(dead_code, reason = "mirrors domain/wire status states")]
    Degraded,
}

/// Delivery-agnostic native scheduler backend returned by [`use_case_status`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SchedulerBackendOutcome {
    /// Linux `systemd --user`.
    SystemdUser,
    /// macOS `launchd`.
    Launchd,
    /// Windows Task Scheduler.
    TaskScheduler,
    /// No native scheduler installed/detected.
    None,
}

/// Latest snapshot summary returned by [`use_case_status`].
#[derive(Debug, Clone)]
pub(crate) struct LastSnapshotOutcome {
    /// Snapshot ID.
    pub(crate) id: String,
    /// RFC 3339 UTC timestamp.
    pub(crate) created_at: String,
    /// Trigger reason.
    pub(crate) reason: SnapshotReason,
    /// Entry count in manifest.
    pub(crate) file_count: u64,
    /// Total deduplicated compressed bytes referenced by the manifest.
    pub(crate) dedup_bytes: u64,
    /// Whether credential-flagged files were captured.
    pub(crate) contains_credentials: bool,
}

/// Scheduler posture summary returned by [`use_case_status`].
#[derive(Debug, Clone)]
pub(crate) struct SchedulerStatusOutcome {
    /// Whether the managed scheduler unit is installed.
    pub(crate) installed: bool,
    /// Platform scheduler backend.
    pub(crate) backend: SchedulerBackendOutcome,
    /// Configured run interval in seconds, when known.
    pub(crate) interval_seconds: Option<u64>,
    /// RFC 3339 UTC timestamp of the last scheduled run, when known.
    pub(crate) last_run_at: Option<String>,
    /// True when the heartbeat is overdue.
    pub(crate) stale: bool,
}

/// Security posture summary returned by [`use_case_status`].
#[derive(Debug, Clone)]
pub(crate) struct SecurityStatusOutcome {
    /// Effective credential opt-in switch.
    pub(crate) include_credentials: bool,
    /// RFC 3339 UTC timestamp when opt-in was enabled (non-null iff enabled).
    pub(crate) include_credentials_enabled_at: Option<String>,
    /// Store directory permission mode label.
    pub(crate) store_mode: String,
}

/// Plain result returned by [`use_case_status`].
#[derive(Debug, Clone)]
pub(crate) struct StatusOutcome {
    /// Repository state.
    pub(crate) state: StatusStateOutcome,
    /// Unique sorted IDs of detected/tracked agents.
    pub(crate) tracked_agents: Vec<String>,
    /// Count of drifted entries relative to the latest snapshot.
    pub(crate) drifted_count: u64,
    /// Latest snapshot metadata, if any.
    pub(crate) last_snapshot: Option<LastSnapshotOutcome>,
    /// Native OS scheduler posture.
    pub(crate) scheduler: SchedulerStatusOutcome,
    /// Credential opt-in and store mode posture.
    pub(crate) security: SecurityStatusOutcome,
}

/// Delivery-agnostic input for [`use_case_snap`].
#[derive(Debug, Clone)]
pub(crate) struct SnapInput {
    /// Optional human-readable snapshot label (`1..=128` chars).
    pub(crate) label: Option<String>,
    /// Trigger reason recorded in the snapshot manifest.
    pub(crate) reason: SnapshotReason,
    /// Skip writing a new snapshot when tracked content matches the latest manifest.
    pub(crate) if_changed: bool,
}

/// Plain result returned by [`use_case_snap`].
#[derive(Debug, Clone)]
pub(crate) struct SnapOutcome {
    /// True when a new manifest was written.
    pub(crate) created: bool,
    /// Snapshot trigger reason.
    pub(crate) reason: SnapshotReason,
    /// Created snapshot ID, or latest unchanged snapshot ID.
    pub(crate) snapshot_id: Option<String>,
    /// True only when opt-in is enabled and at least one credential file was captured.
    pub(crate) contains_credentials: bool,
    /// Count of entries skipped by policy or debounce.
    pub(crate) skipped_count: u64,
    /// Newly written compressed CAS bytes (`0` when `created` is `false`).
    pub(crate) dedup_bytes: u64,
}

/// Delivery-agnostic input for [`use_case_list`].
#[derive(Debug, Clone)]
pub(crate) struct ListInput {
    /// Maximum number of snapshots to return (`1..=200`).
    pub(crate) limit: u32,
    /// Opaque pagination cursor from a previous call.
    pub(crate) cursor: Option<String>,
    /// Optional agent identifier filter.
    pub(crate) agent: Option<String>,
}

/// Single snapshot summary returned by [`use_case_list`].
#[derive(Debug, Clone)]
pub(crate) struct SnapshotSummaryOutcome {
    /// Snapshot ID.
    pub(crate) id: String,
    /// RFC 3339 UTC timestamp.
    pub(crate) created_at: String,
    /// Trigger reason.
    pub(crate) reason: SnapshotReason,
    /// Optional human label.
    pub(crate) label: Option<String>,
    /// Unique sorted agent IDs present in this snapshot.
    pub(crate) agents: Vec<String>,
    /// Entry count.
    pub(crate) file_count: u64,
    /// Deduplicated compressed bytes referenced by this manifest.
    pub(crate) dedup_bytes: u64,
    /// Whether credential-flagged files are present.
    pub(crate) contains_credentials: bool,
    /// Whether rotating auth files are present.
    pub(crate) contains_rotating_auth: bool,
}

/// Plain result returned by [`use_case_list`].
#[derive(Debug, Clone)]
pub(crate) struct ListOutcome {
    /// Effective page bound (`1..=200`).
    pub(crate) limit: u32,
    /// Opaque pagination cursor, if more entries remain.
    pub(crate) next_cursor: Option<String>,
    /// Newest-first snapshot metadata summaries.
    pub(crate) snapshots: Vec<SnapshotSummaryOutcome>,
}

/// Delivery-agnostic endpoint selector for [`use_case_diff`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DiffTargetInput {
    /// Current live configuration tree.
    Live,
    /// Raw snapshot identifier validated by [`use_case_diff`].
    Snapshot(String),
}

/// Delivery-agnostic input for [`use_case_diff`].
#[derive(Debug, Clone)]
pub(crate) struct DiffInput {
    /// Baseline endpoint (defaults to the latest snapshot when `None`).
    pub(crate) from: Option<DiffTargetInput>,
    /// Target endpoint.
    pub(crate) to: DiffTargetInput,
    /// Optional canonical relative path filter.
    pub(crate) path: Option<String>,
    /// Emit file statistics only without unified diff hunks.
    pub(crate) stat_only: bool,
    /// Maximum unified diff lines per file (`1..=200`).
    pub(crate) max_lines: u32,
    /// Reveal credential-flagged file diffs (permitted only when `interactive_tty` is `true`).
    pub(crate) show_secrets: bool,
    /// True only when the caller confirmed an interactive non-JSON terminal.
    pub(crate) interactive_tty: bool,
}

/// Delivery-agnostic per-file diff classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiffStatusOutcome {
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

/// Single file diff entry returned by [`use_case_diff`].
#[derive(Debug, Clone)]
pub(crate) struct FileDiffOutcome {
    /// Canonical relative path.
    pub(crate) path: String,
    /// Owning agent ID, if known.
    pub(crate) agent: Option<String>,
    /// Diff classification.
    pub(crate) status: DiffStatusOutcome,
    /// True for binary content.
    pub(crate) binary: bool,
    /// True when content was suppressed by credential/secret policy.
    pub(crate) redacted: bool,
    /// Byte length (`None` when redacted).
    pub(crate) size_bytes: Option<u64>,
    /// Short lowercase SHA-256 hex prefix (`None` when redacted).
    pub(crate) sha256_prefix: Option<String>,
    /// Unified diff text, redaction marker, or `None`.
    pub(crate) hunk: Option<String>,
    /// Added line count.
    pub(crate) lines_added: u64,
    /// Removed line count.
    pub(crate) lines_removed: u64,
}

/// Plain result returned by [`use_case_diff`].
#[derive(Debug, Clone)]
pub(crate) struct DiffOutcome {
    /// Baseline snapshot ID, `"live"`, or `None` when store is empty.
    pub(crate) from: Option<String>,
    /// Target snapshot ID or `"live"`.
    pub(crate) to: String,
    /// True when stat-only output was requested.
    pub(crate) stat_only: bool,
    /// Effective per-file line limit (`1..=200`).
    pub(crate) max_lines: u32,
    /// True when hunks were truncated by line or payload caps.
    pub(crate) truncated: bool,
    /// Per-file diff entries.
    pub(crate) files: Vec<FileDiffOutcome>,
}

/// Delivery-agnostic input for [`use_case_restore_dry_run`].
#[derive(Debug, Clone)]
pub(crate) struct RestorePreviewInput {
    /// Target snapshot ID (defaults to the latest snapshot when `None`).
    pub(crate) snapshot_id: Option<String>,
    /// Optional canonical relative path subset filter.
    pub(crate) paths: Vec<String>,
}

/// Delivery-agnostic input for [`use_case_restore_confirm`].
#[derive(Debug, Clone)]
pub(crate) struct RestoreConfirmInput {
    /// Target snapshot ID (defaults to the latest snapshot when `None`).
    pub(crate) snapshot_id: Option<String>,
    /// Optional canonical relative path subset filter.
    pub(crate) paths: Vec<String>,
    /// One-time confirmation token minted during dry-run preview.
    pub(crate) confirm_token: String,
}

/// Delivery-agnostic restore phase returned by restore use cases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestorePhaseOutcome {
    /// Dry-run preview emitting `confirm_token`.
    Preview,
    /// Applied restore after mandatory `pre-restore` safety snapshot.
    Applied,
}

/// Delivery-agnostic per-file restore action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestoreActionOutcome {
    /// Replace an existing live entry.
    Restore,
    /// Remove a live entry created after the target snapshot.
    #[expect(dead_code, reason = "mirrors domain/wire restore actions")]
    Delete,
    /// Recreate a missing live entry.
    Create,
    /// Skip a credential-flagged entry under active policy.
    SkipCredential,
    /// Live entry already matches target.
    Unchanged,
}

/// Single file entry inside [`RestoreOutcome`].
#[derive(Debug, Clone)]
pub(crate) struct RestoreFileOutcome {
    /// Canonical relative path.
    pub(crate) path: String,
    /// Planned or applied action.
    pub(crate) action: RestoreActionOutcome,
    /// Whether entry is credential-flagged.
    pub(crate) is_credential: bool,
}

/// Plain result returned by restore/undo preview and apply use cases.
#[derive(Debug, Clone)]
pub(crate) struct RestoreOutcome {
    /// Preview or applied phase.
    pub(crate) phase: RestorePhaseOutcome,
    /// Target snapshot ID.
    pub(crate) target_snapshot_id: String,
    /// Confirmation token emitted only in preview phase.
    pub(crate) confirm_token: Option<String>,
    /// UTC expiry timestamp emitted only in preview phase.
    pub(crate) expires_at: Option<String>,
    /// Pre-restore safety snapshot ID emitted only in applied phase.
    pub(crate) safety_snapshot_id: Option<String>,
    /// Number of entries applied (`0` in preview phase).
    pub(crate) restored_count: u64,
    /// Number of credential-flagged entries skipped.
    pub(crate) skipped_credential_count: u64,
    /// Per-file planned or applied entries.
    pub(crate) files: Vec<RestoreFileOutcome>,
    /// Non-fatal warnings scoped to the restore payload.
    pub(crate) warnings: Vec<String>,
}

/// Plain result returned by [`use_case_export`].
#[derive(Debug, Clone)]
pub(crate) struct ExportOutcome {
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
    /// Encrypted ciphertext bytes written (`None` for `plain-dir` or dry-run).
    pub(crate) ciphertext_bytes: Option<u64>,
    /// Whether credential-flagged files are included.
    pub(crate) contains_credentials: bool,
    /// Number of policy-skipped credential files.
    pub(crate) skipped_credential_count: u64,
    /// Immutable bundle basename emitted when exporting with `--to <dir>`.
    pub(crate) bundle_filename: Option<String>,
    /// Lowercase hex SHA-256 of ciphertext emitted when exporting with `--to <dir>`.
    pub(crate) bundle_sha256: Option<String>,
    /// Whether the `.sha256` sidecar was written (emitted with `--to <dir>`).
    pub(crate) checksum_file_written: Option<bool>,
}

/// Single file entry inside [`ImportOutcome`].
#[derive(Debug, Clone)]
pub(crate) struct ImportFileOutcome {
    /// Canonical relative path.
    pub(crate) path: String,
    /// Planned or applied action.
    pub(crate) action: RestoreActionOutcome,
    /// Whether entry is credential-flagged.
    pub(crate) is_credential: bool,
    /// Redacted placeholder target (`{{HOME}}/...`, `{{CONFIG}}/...`, `{{DATA}}/...`).
    pub(crate) mapped_target: Option<String>,
}

/// Plain result returned by [`use_case_import`].
#[derive(Debug, Clone)]
pub(crate) struct ImportOutcome {
    /// Preview or applied phase.
    pub(crate) phase: RestorePhaseOutcome,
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
    pub(crate) files: Vec<ImportFileOutcome>,
    /// Non-fatal warnings scoped to the import payload.
    pub(crate) warnings: Vec<String>,
    /// Source OS platform recorded in the bundle header, when present.
    pub(crate) source_platform: Option<String>,
    /// Destination OS platform receiving the import.
    pub(crate) target_platform: Option<String>,
    /// Agent slugs selected via `--agent`, when filtered.
    pub(crate) filtered_agents: Option<Vec<String>>,
}

/// Delivery-agnostic health check status returned by [`use_case_doctor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DoctorCheckStatusOutcome {
    /// Check passed.
    Pass,
    /// Non-fatal warning.
    Warn,
    /// Health check failed.
    Fail,
    /// Check skipped (not applicable).
    Skip,
}

/// Single health check result inside [`DoctorOutcome`].
#[derive(Debug, Clone)]
pub(crate) struct DoctorCheckOutcome {
    /// Stable lowercase identifier.
    pub(crate) id: String,
    /// Outcome status.
    pub(crate) status: DoctorCheckStatusOutcome,
    /// Concise contextual message.
    pub(crate) message: String,
    /// Optional remediation hint.
    pub(crate) hint: Option<String>,
}

/// Omarchy exclusion summary inside [`DoctorOutcome`].
#[derive(Debug, Clone)]
pub(crate) struct OmarchyExclusionsOutcome {
    /// Whether Omarchy config or stock symlinks were detected.
    pub(crate) detected: bool,
    /// Count of stock Omarchy symlinks skipped.
    pub(crate) skipped_symlink_count: u64,
    /// True when Tier-0 account stores are hard-excluded unconditionally.
    pub(crate) account_store_excluded: bool,
    /// Active exclusion rules.
    pub(crate) rules: Vec<String>,
}

/// Dangling symlink record inside [`DoctorOutcome`].
#[derive(Debug, Clone)]
pub(crate) struct BrokenSymlinkOutcome {
    /// Canonical relative path of the dangling symlink.
    pub(crate) path: String,
    /// Owning agent ID, if known.
    pub(crate) agent: Option<String>,
    /// Redacted explanation.
    pub(crate) reason: String,
}

/// Plain result returned by [`use_case_doctor`].
#[derive(Debug, Clone)]
pub(crate) struct DoctorOutcome {
    /// True when zero checks failed.
    pub(crate) healthy: bool,
    /// Individual health checks.
    pub(crate) checks: Vec<DoctorCheckOutcome>,
    /// True when legacy v1 `bak/config.json` was detected (never mutated).
    pub(crate) v1_detected_read_only: bool,
    /// Omarchy stock symlink and Tier-0 account store exclusions.
    pub(crate) omarchy_exclusions: OmarchyExclusionsOutcome,
    /// Broken symlinks detected without dereferencing targets.
    pub(crate) broken_symlinks: Vec<BrokenSymlinkOutcome>,
    /// Effective credential opt-in status.
    pub(crate) include_credentials: bool,
    /// RFC 3339 UTC timestamp when opt-in was enabled.
    pub(crate) include_credentials_enabled_at: Option<String>,
}

/// Plain result returned by [`use_case_schedule`].
#[derive(Debug, Clone)]
pub(crate) struct ScheduleOutcome {
    /// Scheduler action (`install`, `remove`, `status`).
    pub(crate) action: &'static str,
    /// Validated profile slug.
    pub(crate) profile: String,
    /// Platform scheduler backend.
    pub(crate) backend: SchedulerBackendOutcome,
    /// Whether the timer is currently installed.
    pub(crate) installed: bool,
    /// Whether the timer is enabled.
    pub(crate) enabled: Option<bool>,
    /// Configured run interval in seconds, when known.
    pub(crate) interval_seconds: Option<u64>,
}

/// Single hook configuration snippet returned by [`build_hook_snippet`] and [`use_case_hook_info`].
#[derive(Debug, Clone)]
pub(crate) struct HookSnippetOutcome {
    /// Agent identifier.
    pub(crate) agent: &'static str,
    /// Canonical relative target config path.
    pub(crate) target_path: &'static str,
    /// Ready-to-use JSON snippet for the agent's hook config.
    pub(crate) snippet: String,
}

/// Plain result returned by [`use_case_hook_info`].
#[derive(Debug, Clone)]
pub(crate) struct HookInfoOutcome {
    /// Action (`install` or `status`).
    pub(crate) action: &'static str,
    /// Active normal debounce window in seconds.
    pub(crate) debounce_seconds: u64,
    /// Active volatile debounce window in seconds (`.claude.json`).
    pub(crate) volatile_debounce_seconds: u64,
    /// Agent hook snippet payloads when `action == "install"`.
    pub(crate) snippets: Vec<HookSnippetOutcome>,
}

/// Plain result returned by [`use_case_config`].
#[derive(Debug, Clone)]
pub(crate) struct ConfigOutcome {
    /// Action (`show`, `get`, or `set`).
    pub(crate) action: &'static str,
    /// Effective credential opt-in status.
    pub(crate) include_credentials: bool,
    /// RFC 3339 UTC timestamp when opt-in was enabled.
    pub(crate) include_credentials_enabled_at: Option<String>,
    /// Normal debounce window in seconds.
    pub(crate) debounce_seconds: u64,
    /// Volatile debounce window in seconds.
    pub(crate) volatile_debounce_seconds: u64,
    /// Symlink policy label.
    pub(crate) symlink_policy: String,
    /// Optional queried/updated key name.
    pub(crate) key: Option<String>,
    /// Optional queried/updated value.
    pub(crate) value: Option<String>,
}

pub(crate) fn acquire_store_lock(
    store: &FlatCasStore,
    fs: OsFs,
) -> Result<bak_core::LockGuard, CliError> {
    let state_rel = CanonicalRelPath::parse("state")
        .map_err(|err| CliError::validation(format!("store lock dir: {err}")))?;
    let lock_rel = CanonicalRelPath::parse(SCHEDULER_LOCK_REL)
        .map_err(|err| CliError::validation(format!("store lock path: {err}")))?;
    fs.ensure_private_dir(store.root(), Some(&state_rel))?;
    match fs.try_lock_exclusive(store.root(), &lock_rel) {
        Ok(guard) => Ok(guard),
        Err(FsError::WouldBlock) => Err(CliError::new(
            ErrorCode::LockBusy,
            "lock store: exclusive store lock is already held",
            true,
            Some("retry after the active snapshot operation completes".to_owned()),
        )),
        Err(err) => Err(CliError::from(err)),
    }
}

pub(crate) fn resolve_target_snapshot_id(
    store: &FlatCasStore,
    fs: OsFs,
    explicit: Option<&str>,
) -> Result<SnapshotId, CliError> {
    if let Some(raw) = explicit {
        return SnapshotId::parse(raw)
            .map_err(|err| CliError::validation(format!("restore snapshot id: {err}")));
    }
    store
        .list_manifests(&fs, 1, None)?
        .manifests
        .into_iter()
        .next()
        .map(|m| m.snapshot_id)
        .ok_or_else(|| CliError::env_missing("restore: no snapshots exist in store", None))
}

pub(crate) fn parse_path_filter(
    raw_paths: &[String],
) -> Result<Option<Vec<CanonicalRelPath>>, CliError> {
    if raw_paths.is_empty() {
        return Ok(None);
    }
    let parsed = raw_paths
        .iter()
        .map(|raw| {
            CanonicalRelPath::parse(raw)
                .map_err(|err| CliError::validation(format!("restore path: {err}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some(parsed))
}

pub(crate) fn mint_token_digest(
    snapshot_id: &SnapshotId,
    now_unix: i64,
    live_fp: &BlobDigest,
    bundle_fp: Option<&BlobDigest>,
) -> BlobDigest {
    let mut payload = Vec::with_capacity(128);
    payload.extend_from_slice(snapshot_id.as_str().as_bytes());
    payload.extend_from_slice(&now_unix.to_le_bytes());
    payload.extend_from_slice(live_fp.as_bytes());
    if let Some(bfp) = bundle_fp {
        payload.extend_from_slice(bfp.as_bytes());
    }
    sha256_bytes(&payload)
}

pub(crate) fn parse_digest_hex(hex: &str) -> Result<BlobDigest, CliError> {
    BlobDigest::parse_hex(bak_core::HashAlgorithm::Sha256, hex)
        .map_err(|err| CliError::new(ErrorCode::CasCorrupt, err.to_string(), false, None))
}

pub(crate) fn validate_label(raw: Option<&str>) -> Result<Option<String>, CliError> {
    let Some(label) = raw else {
        return Ok(None);
    };
    let trimmed = label.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > MAX_LABEL_CHARS
        || trimmed.chars().any(char::is_control)
    {
        return Err(CliError::validation(format!(
            "label must be 1..={MAX_LABEL_CHARS} chars without control characters"
        )));
    }
    Ok(Some(trimmed.to_owned()))
}

pub(crate) const fn interval_to_seconds(interval: ScheduleInterval) -> u64 {
    match interval {
        ScheduleInterval::Minutes(m) => (m as u64) * 60,
        ScheduleInterval::Hourly => 3600,
        ScheduleInterval::Daily { .. } => 86_400,
    }
}

pub(crate) const fn symlink_policy_str(policy: SymlinkPolicy) -> &'static str {
    match policy {
        SymlinkPolicy::PlatformDefault => "platform-default",
        SymlinkPolicy::PreserveRelative => "preserve-relative",
        SymlinkPolicy::CopyContent => "copy-content",
        SymlinkPolicy::Skip => "skip",
    }
}
