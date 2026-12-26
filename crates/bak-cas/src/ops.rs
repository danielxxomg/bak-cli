//! High-level local snapshot, debounce, preview, atomic restore, rollback, and undo operations.

use std::collections::HashSet;

use bak_core::{
    AppConfig, BlobDigest, CanonicalRelPath, CaseFoldKey, CoreError, DryRun, EntryKind, FsError,
    RestoreError, RestorePlan, RestoreTarget, RestoreToken, SafeFs, SensitivityClass, SkipDecision,
    SnapshotId, SnapshotReason, VerifiedRoot, classify_path, is_omarchy_stock_symlink,
    is_rotating_auth, is_volatile_debounce_target, should_skip_snapshot,
    validate_relative_symlink_target,
};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::error::CasError;
use crate::store::{
    FlatCasStore, MANIFEST_FORMAT_VERSION, StoredEntryKind, StoredManifest, StoredManifestEntry,
};

/// Default TTL for restore confirmation tokens (15 minutes).
pub const RESTORE_TOKEN_TTL_SECONDS: i64 = 15 * 60;

const UNDO_PAGE_LIMIT: usize = 200;

/// Verdict returned by [`check_debounce`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DebounceStatus {
    /// Entry may be snapshotted immediately.
    Allowed,
    /// Entry is still within its debounce window and should be skipped.
    Debounced {
        /// Configured debounce window in seconds.
        window_seconds: u64,
        /// Elapsed seconds since the previous snapshot.
        elapsed_seconds: u64,
    },
}

impl DebounceStatus {
    /// Returns `true` when the entry should be skipped due to debounce.
    #[must_use]
    pub const fn is_debounced(self) -> bool {
        matches!(self, Self::Debounced { .. })
    }
}

/// Raw entry supplied to [`create_snapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotInputEntry {
    /// Canonical relative path beneath the backed-up root.
    pub path: CanonicalRelPath,
    /// Entry kind (regular file or symlink).
    pub kind: EntryKind,
    /// POSIX permission mode bits (or synthesized equivalent on Windows).
    pub mode: u32,
    /// Last modification time in Unix seconds.
    pub mtime_unix: i64,
    /// Exact raw bytes for regular files (`None` for symlinks).
    pub bytes: Option<Vec<u8>>,
}

impl SnapshotInputEntry {
    /// Constructs a regular-file snapshot input entry.
    #[must_use]
    pub const fn regular(
        path: CanonicalRelPath,
        bytes: Vec<u8>,
        mode: u32,
        mtime_unix: i64,
    ) -> Self {
        Self {
            path,
            kind: EntryKind::Regular,
            mode,
            mtime_unix,
            bytes: Some(bytes),
        }
    }

    /// Constructs a symlink snapshot input entry without dereferencing its target.
    #[must_use]
    pub const fn symlink(
        path: CanonicalRelPath,
        target: String,
        mode: u32,
        mtime_unix: i64,
    ) -> Self {
        Self {
            path,
            kind: EntryKind::Symlink { target },
            mode,
            mtime_unix,
            bytes: None,
        }
    }
}

/// Parameters controlling a [`create_snapshot`] call.
#[derive(Debug, Clone)]
pub struct SnapshotRequest<'a> {
    /// Snapshot trigger reason.
    pub reason: SnapshotReason,
    /// Optional human-readable snapshot label.
    pub label: Option<&'a str>,
    /// Current Unix timestamp in seconds.
    pub now_unix: i64,
    /// Skip creating a snapshot when the live fingerprint matches the latest manifest.
    pub if_changed: bool,
    /// Active validated application configuration.
    pub config: &'a AppConfig,
    /// Candidate entries collected from the live root.
    pub entries: Vec<SnapshotInputEntry>,
}

/// Outcome returned by [`create_snapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotOutcome {
    /// Created snapshot identifier, or `None` when skipped by debounce/dedup/empty input.
    pub snapshot_id: Option<SnapshotId>,
    /// `true` if a new manifest was written.
    pub created: bool,
    /// `true` if `if_changed` detected an identical fingerprint and skipped writing.
    pub deduped_snapshot: bool,
    /// Count of entries recorded in the created manifest.
    pub file_count: usize,
    /// Count of newly stored CAS blobs.
    pub new_blobs: usize,
    /// Total compressed bytes written for newly stored blobs.
    pub compressed_bytes_written: u64,
    /// Count of Tier-1 credential entries skipped.
    pub skipped_credentials: usize,
    /// Count of Tier-0 always-excluded entries skipped.
    pub skipped_always_excluded: usize,
    /// Count of entries skipped due to debounce windows.
    pub skipped_debounced: usize,
}

/// Per-file action planned during restore preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreFileAction {
    /// Existing live file will be replaced with snapshot content.
    Restore,
    /// Missing live file will be recreated.
    Create,
    /// Entry scheduled for deletion.
    Delete,
    /// Tier-1 credential entry skipped because `include_credentials` is disabled.
    SkipCredential,
    /// Live entry already matches snapshot content.
    Unchanged,
}

/// Preview entry metadata returned by [`preview_restore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePreviewFile {
    /// Canonical relative path.
    pub path: CanonicalRelPath,
    /// Planned restore action.
    pub action: RestoreFileAction,
    /// Whether this path is classified as a credential file.
    pub is_credential: bool,
}

/// User-facing preview envelope produced alongside [`RestorePlan<DryRun>`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePreview {
    /// Target snapshot identifier.
    pub target_snapshot_id: SnapshotId,
    /// Confirmation token (`ctok_<hash16>`) bound to live state and TTL.
    pub confirm_token: String,
    /// Token expiration timestamp in Unix seconds.
    pub expires_at_unix: i64,
    /// Token expiration timestamp in RFC 3339 UTC format.
    pub expires_at_rfc3339: String,
    /// Number of targets scheduled for apply (always `0` in preview phase wire output).
    pub planned_count: usize,
    /// Number of credential entries skipped by policy.
    pub skipped_credential_count: usize,
    /// Detailed per-file preview entries.
    pub files: Vec<RestorePreviewFile>,
    /// Non-fatal policy warnings.
    pub warnings: Vec<String>,
}

/// Outcome returned after a confirmed [`apply_restore`] or [`undo_latest_restore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreApplied {
    /// Restored target snapshot identifier.
    pub target_snapshot_id: SnapshotId,
    /// Pre-restore safety snapshot identifier written before any mutation.
    pub safety_snapshot_id: SnapshotId,
    /// Number of target entries written atomically.
    pub restored_count: usize,
    /// Number of credential entries skipped by policy.
    pub skipped_credential_count: usize,
    /// Per-file actions completed.
    pub files: Vec<RestorePreviewFile>,
    /// Non-fatal warnings recorded during execution.
    pub warnings: Vec<String>,
}

/// Computes the SHA-256 [`BlobDigest`] for arbitrary bytes.
///
/// # Examples
///
/// ```
/// use bak_cas::sha256_bytes;
///
/// let digest = sha256_bytes(b"");
/// assert_eq!(
///     digest.to_hex(),
///     "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
/// );
/// ```
#[must_use]
pub fn sha256_bytes(data: &[u8]) -> BlobDigest {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let raw: [u8; 32] = hasher.finalize().into();
    BlobDigest::sha256(raw)
}

/// Derives a deterministic sortable [`SnapshotId`] from a UTC timestamp and canonical bytes.
///
/// # Errors
///
/// Returns [`CasError::TimestampOutOfRange`] if `created_at_unix` is outside `1970..=9999`,
/// or [`CasError::Core`] if snapshot ID validation fails.
pub fn compute_snapshot_id(
    created_at_unix: i64,
    manifest_canonical_bytes: &[u8],
) -> Result<SnapshotId, CasError> {
    let ts = format_utc_timestamp(created_at_unix)?;
    let digest = sha256_bytes(manifest_canonical_bytes);
    SnapshotId::new(&ts, &digest.short_hex8())
        .map_err(CoreError::from)
        .map_err(CasError::from)
}

/// Formats a Unix timestamp as compact UTC `YYYYMMDDTHHMMSSZ` (without external clock crates).
///
/// # Errors
///
/// Returns [`CasError::TimestampOutOfRange`] if `unix_seconds` falls outside `1970..=9999`.
pub fn format_utc_timestamp(unix_seconds: i64) -> Result<String, CasError> {
    let (year, month, day, hour, minute, second) = unix_to_utc_parts(unix_seconds)?;
    Ok(format!(
        "{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z"
    ))
}

/// Formats a Unix timestamp as RFC 3339 UTC `YYYY-MM-DDTHH:MM:SSZ`.
///
/// # Errors
///
/// Returns [`CasError::TimestampOutOfRange`] if `unix_seconds` falls outside `1970..=9999`.
pub fn format_rfc3339_utc(unix_seconds: i64) -> Result<String, CasError> {
    let (year, month, day, hour, minute, second) = unix_to_utc_parts(unix_seconds)?;
    Ok(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
    ))
}

/// Computes a deterministic SHA-256 fingerprint over sorted `(key, kind, digest)` tuples.
#[must_use]
pub fn compute_live_fingerprint(
    entries: &[(CaseFoldKey, EntryKind, Option<BlobDigest>)],
) -> BlobDigest {
    let mut ordered: Vec<&(CaseFoldKey, EntryKind, Option<BlobDigest>)> = entries.iter().collect();
    ordered.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = Sha256::new();
    for (key, kind, digest) in ordered {
        let key_bytes = key.as_str().as_bytes();
        hasher.update((key_bytes.len() as u64).to_le_bytes());
        hasher.update(key_bytes);

        match kind {
            EntryKind::Regular => hasher.update([0u8]),
            EntryKind::Symlink { target } => {
                hasher.update([1u8]);
                let target_bytes = target.as_bytes();
                hasher.update((target_bytes.len() as u64).to_le_bytes());
                hasher.update(target_bytes);
            }
        }

        match digest {
            None => hasher.update([0u8]),
            Some(d) => {
                hasher.update([1u8]);
                hasher.update(d.as_bytes());
            }
        }
    }

    let raw: [u8; 32] = hasher.finalize().into();
    BlobDigest::sha256(raw)
}

/// Evaluates whether `path` falls within its debounce window (`60s` normal / `900s` volatile).
#[must_use]
pub fn check_debounce(
    path: &CanonicalRelPath,
    last_snapshot_unix: Option<i64>,
    now_unix: i64,
    cfg: &AppConfig,
) -> DebounceStatus {
    let window_seconds = if is_volatile_debounce_target(path) {
        cfg.volatile_debounce_seconds
    } else {
        cfg.debounce_seconds
    };

    let Some(last_unix) = last_snapshot_unix else {
        return DebounceStatus::Allowed;
    };

    // Allow snapshot immediately if the system clock jumped backwards.
    let Ok(elapsed_seconds) = u64::try_from(now_unix.saturating_sub(last_unix)) else {
        return DebounceStatus::Allowed;
    };

    if elapsed_seconds < window_seconds {
        DebounceStatus::Debounced {
            window_seconds,
            elapsed_seconds,
        }
    } else {
        DebounceStatus::Allowed
    }
}

/// Captures exact local snapshots into `store`, enforcing exclusions, debounce, and dedup.
///
/// Exact raw bytes are stored verbatim without redaction placeholders.
///
/// # Errors
///
/// Returns [`CasError`] if config validation fails, duplicate paths are supplied,
/// a regular entry lacks bytes, or storage I/O fails.
pub fn create_snapshot<F: SafeFs>(
    store: &FlatCasStore,
    fs: &F,
    req: SnapshotRequest<'_>,
) -> Result<SnapshotOutcome, CasError> {
    req.config.validate().map_err(CoreError::from)?;

    let bypass_debounce = matches!(
        req.reason,
        SnapshotReason::Manual | SnapshotReason::PreRestore | SnapshotReason::PreExport
    );
    let mut debounce_state = if bypass_debounce {
        indexmap::IndexMap::new()
    } else {
        store.read_debounce_state(fs)?
    };

    let filtered = filter_snapshot_entries(
        req.entries,
        req.config,
        req.now_unix,
        bypass_debounce,
        &debounce_state,
    )?;
    let (skipped_credentials, skipped_always_excluded, skipped_debounced) = (
        filtered.skipped_credentials,
        filtered.skipped_always_excluded,
        filtered.skipped_debounced,
    );
    let mut prepared = filtered.prepared;

    // Allow empty PreRestore manifests for rollback bookkeeping; skip ordinary empty snapshots.
    if prepared.is_empty() && req.reason != SnapshotReason::PreRestore {
        return Ok(SnapshotOutcome {
            snapshot_id: None,
            created: false,
            deduped_snapshot: false,
            file_count: 0,
            new_blobs: 0,
            compressed_bytes_written: 0,
            skipped_credentials,
            skipped_always_excluded,
            skipped_debounced,
        });
    }

    prepared.sort_by_key(|a| a.0.path.case_fold_key());

    let latest_manifest = store
        .list_manifests(fs, 1, None)?
        .manifests
        .into_iter()
        .next();

    if req.if_changed
        && let Some(prev) = latest_manifest.as_ref()
        && is_dedup_snapshot(prev, &prepared)
    {
        return Ok(SnapshotOutcome {
            snapshot_id: Some(prev.snapshot_id.clone()),
            created: false,
            deduped_snapshot: true,
            file_count: prepared.len(),
            new_blobs: 0,
            compressed_bytes_written: 0,
            skipped_credentials,
            skipped_always_excluded,
            skipped_debounced,
        });
    }

    let committed_digests: HashSet<BlobDigest> = latest_manifest
        .into_iter()
        .flat_map(|m| m.entries.into_iter().filter_map(|e| e.digest))
        .collect();
    let persisted = persist_snapshot_blobs(store, fs, prepared, &committed_digests)?;
    let placeholder_id = SnapshotId::new(&format_utc_timestamp(req.now_unix)?, "00000000")
        .map_err(CoreError::from)?;
    let mut manifest = StoredManifest {
        format_version: MANIFEST_FORMAT_VERSION,
        snapshot_id: placeholder_id,
        created_at_unix: req.now_unix,
        reason: req.reason,
        label: req.label.map(ToOwned::to_owned),
        contains_credentials: persisted.contains_credentials,
        contains_rotating_auth: persisted.contains_rotating_auth,
        entries: persisted.entries,
    };

    let seed = manifest.canonical_id_seed_bytes()?;
    let snapshot_id = compute_snapshot_id(req.now_unix, &seed)?;
    manifest.snapshot_id = snapshot_id.clone();

    store.put_manifest(fs, &manifest)?;

    if !bypass_debounce {
        for entry in &manifest.entries {
            debounce_state.insert(entry.path.case_fold_key().as_str().to_owned(), req.now_unix);
        }
        store.write_debounce_state(fs, &debounce_state)?;
    }

    Ok(SnapshotOutcome {
        snapshot_id: Some(snapshot_id),
        created: true,
        deduped_snapshot: false,
        file_count: manifest.entries.len(),
        new_blobs: persisted.new_blobs,
        compressed_bytes_written: persisted.compressed_bytes_written,
        skipped_credentials,
        skipped_always_excluded,
        skipped_debounced,
    })
}

struct FilteredEntries {
    prepared: Vec<(SnapshotInputEntry, Option<BlobDigest>)>,
    skipped_credentials: usize,
    skipped_always_excluded: usize,
    skipped_debounced: usize,
}

struct PersistedEntries {
    entries: Vec<StoredManifestEntry>,
    new_blobs: usize,
    compressed_bytes_written: u64,
    contains_credentials: bool,
    contains_rotating_auth: bool,
}

fn filter_snapshot_entries(
    entries: Vec<SnapshotInputEntry>,
    config: &AppConfig,
    now_unix: i64,
    bypass_debounce: bool,
    debounce_state: &indexmap::IndexMap<String, i64>,
) -> Result<FilteredEntries, CasError> {
    let mut seen_keys = HashSet::with_capacity(entries.len());
    let mut prepared = Vec::with_capacity(entries.len());
    let mut skipped_credentials = 0usize;
    let mut skipped_always_excluded = 0usize;
    let mut skipped_debounced = 0usize;

    for entry in entries {
        if !seen_keys.insert(entry.path.case_fold_key()) {
            return Err(CasError::InvalidState {
                context: "duplicate case-folded entry path in snapshot input".to_owned(),
            });
        }
        match should_skip_snapshot(&entry.path, config.include_credentials) {
            SkipDecision::SkipAlwaysExcluded { .. } => {
                skipped_always_excluded += 1;
                continue;
            }
            SkipDecision::SkipCredential { .. } => {
                skipped_credentials += 1;
                continue;
            }
            SkipDecision::Include => {}
        }
        if let EntryKind::Symlink { ref target } = entry.kind
            && is_omarchy_stock_symlink(target)
        {
            continue;
        }
        if !bypass_debounce {
            let key = entry.path.case_fold_key();
            let last_unix = debounce_state.get(key.as_str()).copied();
            if check_debounce(&entry.path, last_unix, now_unix, config).is_debounced() {
                skipped_debounced += 1;
                continue;
            }
        }
        let digest = match entry.kind {
            EntryKind::Regular => {
                let Some(ref raw) = entry.bytes else {
                    return Err(CasError::InvalidState {
                        context: "regular snapshot entry is missing raw bytes".to_owned(),
                    });
                };
                Some(sha256_bytes(raw))
            }
            EntryKind::Symlink { .. } => None,
        };
        prepared.push((entry, digest));
    }

    Ok(FilteredEntries {
        prepared,
        skipped_credentials,
        skipped_always_excluded,
        skipped_debounced,
    })
}

fn is_dedup_snapshot(
    prev: &StoredManifest,
    prepared: &[(SnapshotInputEntry, Option<BlobDigest>)],
) -> bool {
    let live_fp_items: Vec<(CaseFoldKey, EntryKind, Option<BlobDigest>)> = prepared
        .iter()
        .map(|(e, d)| (e.path.case_fold_key(), e.kind.clone(), *d))
        .collect();
    let prev_items: Vec<(CaseFoldKey, EntryKind, Option<BlobDigest>)> = prev
        .entries
        .iter()
        .map(|e| (e.path.case_fold_key(), e.to_entry_kind(), e.digest))
        .collect();
    compute_live_fingerprint(&prev_items) == compute_live_fingerprint(&live_fp_items)
}

fn persist_snapshot_blobs<F: SafeFs>(
    store: &FlatCasStore,
    fs: &F,
    prepared: Vec<(SnapshotInputEntry, Option<BlobDigest>)>,
    committed_digests: &HashSet<BlobDigest>,
) -> Result<PersistedEntries, CasError> {
    let mut new_blobs = 0usize;
    let mut compressed_bytes_written = 0u64;
    let mut entries = Vec::with_capacity(prepared.len());
    let mut contains_credentials = false;
    let mut contains_rotating_auth = false;

    for (entry, digest) in prepared {
        let (kind, symlink_target, size) = match &entry.kind {
            EntryKind::Regular => {
                let raw = entry.bytes.as_deref().unwrap_or(&[]);
                // Blobs already referenced by the latest committed manifest survived
                // `sync_root`; skip full decompression on them while keeping the size guard.
                let stored = if digest.is_some_and(|d| committed_digests.contains(&d)) {
                    store.put_blob_deferred_committed(fs, raw)?
                } else {
                    store.put_blob_deferred(fs, raw)?
                };
                if stored.was_new {
                    new_blobs += 1;
                    compressed_bytes_written =
                        compressed_bytes_written.saturating_add(stored.compressed_bytes);
                }
                (StoredEntryKind::Regular, None, raw.len() as u64)
            }
            EntryKind::Symlink { target } => (
                StoredEntryKind::Symlink,
                Some(target.clone()),
                target.len() as u64,
            ),
        };

        let sensitivity = classify_path(&entry.path, &[]);
        if matches!(
            sensitivity,
            SensitivityClass::CredentialFile { .. } | SensitivityClass::DetectedSecret { .. }
        ) {
            contains_credentials = true;
        }
        if is_rotating_auth(&entry.path) {
            contains_rotating_auth = true;
        }

        entries.push(StoredManifestEntry {
            path: entry.path,
            kind,
            symlink_target,
            size,
            mtime_unix: entry.mtime_unix,
            mode: entry.mode,
            digest,
        });
    }

    Ok(PersistedEntries {
        entries,
        new_blobs,
        compressed_bytes_written,
        contains_credentials,
        contains_rotating_auth,
    })
}

/// Verifies 100% of target blob digests and returns a [`RestorePlan<DryRun>`] bound to a
/// 15-minute [`RestoreToken`].
///
/// # Errors
///
/// Returns [`CasError`] if the snapshot is missing, any blob fails integrity or size checks,
/// no restorable targets remain, or live filesystem inspection fails.
pub fn preview_restore<F: SafeFs>(
    store: &FlatCasStore,
    fs: &F,
    target_root: &VerifiedRoot,
    snapshot_id: &SnapshotId,
    now_unix: i64,
    include_credentials: bool,
) -> Result<(RestorePlan<DryRun>, RestorePreview), CasError> {
    let manifest = store.get_manifest(fs, snapshot_id)?;
    let mut targets = Vec::with_capacity(manifest.entries.len());
    let mut preview_files = Vec::with_capacity(manifest.entries.len());
    let mut live_fp_items = Vec::with_capacity(manifest.entries.len());
    let mut warnings = Vec::new();
    let mut skipped_credential_count = 0usize;

    for entry in &manifest.entries {
        match should_skip_snapshot(&entry.path, include_credentials) {
            SkipDecision::SkipAlwaysExcluded { .. } => {
                warnings.push(format!(
                    "skipped always-excluded entry {}",
                    entry.path.as_str()
                ));
                continue;
            }
            SkipDecision::SkipCredential { .. } => {
                skipped_credential_count += 1;
                preview_files.push(RestorePreviewFile {
                    path: entry.path.clone(),
                    action: RestoreFileAction::SkipCredential,
                    is_credential: true,
                });
                continue;
            }
            SkipDecision::Include => {}
        }

        let is_credential = matches!(
            classify_path(&entry.path, &[]),
            SensitivityClass::CredentialFile { .. } | SensitivityClass::DetectedSecret { .. }
        );

        let entry_kind = entry.to_entry_kind();
        if entry.kind == StoredEntryKind::Regular {
            let digest = entry.digest.ok_or(CasError::MissingBlobDigest)?;
            // Verify blob existence, size bound, and SHA-256 before issuing a confirm token.
            let _verified = Zeroizing::new(store.get_blob_verified(fs, &digest)?);
        }

        let live_state = read_live_entry(fs, target_root, &entry.path)?;
        let action = match &live_state {
            LiveEntryState::Absent => RestoreFileAction::Create,
            LiveEntryState::Regular { digest, .. } => {
                if entry.kind == StoredEntryKind::Regular && entry.digest == Some(*digest) {
                    RestoreFileAction::Unchanged
                } else {
                    RestoreFileAction::Restore
                }
            }
            LiveEntryState::Symlink { target, .. } => match &entry_kind {
                EntryKind::Symlink {
                    target: desired_target,
                } if desired_target == target => RestoreFileAction::Unchanged,
                _ => RestoreFileAction::Restore,
            },
        };

        live_fp_items.push(live_state.to_fingerprint_item(&entry.path));
        preview_files.push(RestorePreviewFile {
            path: entry.path.clone(),
            action,
            is_credential,
        });
        targets.push(RestoreTarget {
            path: entry.path.clone(),
            kind: entry_kind,
            digest: entry.digest,
            mode: entry.mode,
        });
    }

    let planned = RestorePlan::new(snapshot_id.clone(), targets).map_err(CoreError::from)?;
    let live_fingerprint = compute_live_fingerprint(&live_fp_items);
    let expires_at_unix = now_unix.saturating_add(RESTORE_TOKEN_TTL_SECONDS);
    let expires_at_rfc3339 = format_rfc3339_utc(expires_at_unix)?;
    let token_digest = compute_restore_token_digest(snapshot_id, now_unix, &live_fingerprint);
    let token = RestoreToken::from_digest(&token_digest, expires_at_unix, live_fingerprint);
    let token_str = token.as_str().to_owned();
    let planned_count = planned.targets().len();

    let dry_run = planned.mark_previewed(token, live_fingerprint);
    let preview = RestorePreview {
        target_snapshot_id: snapshot_id.clone(),
        confirm_token: token_str,
        expires_at_unix,
        expires_at_rfc3339,
        planned_count,
        skipped_credential_count,
        files: preview_files,
        warnings,
    };

    Ok((dry_run, preview))
}

/// Confirms `plan`, captures a 100%-covered `PreRestore` safety snapshot, and applies
/// targets atomically with full rollback on mid-batch write failure.
///
/// # Errors
///
/// Returns [`CasError`] on expired/mismatched tokens, live drift conflict, corrupt blobs,
/// safety snapshot failure, or write failure (reporting whether rollback succeeded).
pub fn apply_restore<F: SafeFs>(
    store: &FlatCasStore,
    fs: &F,
    target_root: &VerifiedRoot,
    plan: RestorePlan<DryRun>,
    provided_token: &str,
    now_unix: i64,
    include_credentials: bool,
) -> Result<RestoreApplied, CasError> {
    // Reject expired or wrong tokens before performing any writes or safety snapshots.
    if plan.token().is_expired(now_unix) {
        return Err(CoreError::Restore(RestoreError::TokenExpired).into());
    }
    if !plan.token().matches(provided_token) {
        return Err(CoreError::Restore(RestoreError::TokenMismatch).into());
    }

    let mut live_states = Vec::with_capacity(plan.targets().len());
    let mut live_fp_items = Vec::with_capacity(plan.targets().len());
    for target in plan.targets() {
        let state = read_live_entry(fs, target_root, &target.path)?;
        live_fp_items.push(state.to_fingerprint_item(&target.path));
        live_states.push((target.path.clone(), state));
    }

    let current_fp = compute_live_fingerprint(&live_fp_items);
    if &current_fp != plan.token().live_fingerprint() {
        return Err(CoreError::Restore(RestoreError::DriftConflict).into());
    }

    let payloads = load_verified_payloads(store, fs, plan.targets())?;
    let safety = capture_safety_snapshot(store, fs, live_states, now_unix, include_credentials)?;

    let target_snapshot_id = plan.snapshot_id().clone();
    let confirmed = plan
        .confirm(
            provided_token,
            &current_fp,
            now_unix,
            safety.snapshot_id,
            &safety.covered_keys,
        )
        .map_err(CoreError::from)?;
    let (safety_id, apply_targets) = confirmed.into_apply_targets();
    let applied_files = commit_apply_targets(
        store,
        fs,
        target_root,
        &apply_targets,
        &payloads,
        &safety.rollback_entries,
    )?;

    Ok(RestoreApplied {
        target_snapshot_id,
        safety_snapshot_id: safety_id,
        restored_count: applied_files.len(),
        skipped_credential_count: 0,
        files: applied_files,
        warnings: Vec::new(),
    })
}

fn load_verified_payloads<F: SafeFs>(
    store: &FlatCasStore,
    fs: &F,
    targets: &[RestoreTarget],
) -> Result<Vec<Option<Zeroizing<Vec<u8>>>>, CasError> {
    let mut payloads = Vec::with_capacity(targets.len());
    for target in targets {
        match target.kind {
            EntryKind::Regular => {
                let digest = target.digest.ok_or(CasError::MissingBlobDigest)?;
                payloads.push(Some(Zeroizing::new(store.get_blob_verified(fs, &digest)?)));
            }
            EntryKind::Symlink { .. } => payloads.push(None),
        }
    }
    Ok(payloads)
}

struct SafetyCapture {
    snapshot_id: SnapshotId,
    covered_keys: Vec<CaseFoldKey>,
    rollback_entries: Vec<(CanonicalRelPath, RollbackKind)>,
}

fn capture_safety_snapshot<F: SafeFs>(
    store: &FlatCasStore,
    fs: &F,
    live_states: Vec<(CanonicalRelPath, LiveEntryState)>,
    now_unix: i64,
    include_credentials: bool,
) -> Result<SafetyCapture, CasError> {
    let mut safety_inputs = Vec::new();
    let mut covered_keys = Vec::with_capacity(live_states.len());
    let mut rollback_entries = Vec::with_capacity(live_states.len());

    for (path, state) in live_states {
        covered_keys.push(path.case_fold_key());
        match state {
            LiveEntryState::Absent => rollback_entries.push((path, RollbackKind::Remove)),
            LiveEntryState::Regular {
                bytes,
                mode,
                mtime_unix,
                digest,
            } => {
                safety_inputs.push(SnapshotInputEntry::regular(
                    path.clone(),
                    bytes.to_vec(),
                    mode,
                    mtime_unix,
                ));
                rollback_entries.push((path, RollbackKind::RestoreRegular { digest, mode }));
            }
            LiveEntryState::Symlink {
                target,
                mode,
                mtime_unix,
            } => {
                safety_inputs.push(SnapshotInputEntry::symlink(
                    path.clone(),
                    target.clone(),
                    mode,
                    mtime_unix,
                ));
                rollback_entries.push((path, RollbackKind::RestoreSymlink { target }));
            }
        }
    }

    let safety_cfg = AppConfig {
        include_credentials,
        ..AppConfig::default()
    };
    let safety_outcome = create_snapshot(
        store,
        fs,
        SnapshotRequest {
            reason: SnapshotReason::PreRestore,
            label: Some("pre-restore"),
            now_unix,
            if_changed: false,
            config: &safety_cfg,
            entries: safety_inputs,
        },
    )?;
    let safety_snapshot_id = safety_outcome
        .snapshot_id
        .ok_or_else(|| CasError::InvalidState {
            context: "pre-restore safety snapshot did not produce an id".to_owned(),
        })?;

    Ok(SafetyCapture {
        snapshot_id: safety_snapshot_id,
        covered_keys,
        rollback_entries,
    })
}

fn commit_apply_targets<F: SafeFs>(
    store: &FlatCasStore,
    fs: &F,
    target_root: &VerifiedRoot,
    apply_targets: &[RestoreTarget],
    payloads: &[Option<Zeroizing<Vec<u8>>>],
    rollback_entries: &[(CanonicalRelPath, RollbackKind)],
) -> Result<Vec<RestorePreviewFile>, CasError> {
    let mut touched_indices = Vec::with_capacity(apply_targets.len());
    let mut applied_files = Vec::with_capacity(apply_targets.len());

    for (idx, (target, payload)) in apply_targets.iter().zip(payloads.iter()).enumerate() {
        let write_result = apply_single_target(
            fs,
            target_root,
            target,
            payload.as_ref().map(|buf| buf.as_slice()),
        );
        if let Err(err) = write_result {
            let write_context = err.to_string();
            return match rollback_touched(
                store,
                fs,
                target_root,
                rollback_entries,
                &touched_indices,
            ) {
                Ok(()) => Err(CasError::ApplyFailedRolledBack {
                    context: write_context,
                }),
                Err(rb_err) => Err(CasError::RollbackFailed {
                    write_context,
                    rollback_context: rb_err.to_string(),
                }),
            };
        }
        touched_indices.push(idx);
        let action = match rollback_entries[idx].1 {
            RollbackKind::Remove => RestoreFileAction::Create,
            RollbackKind::RestoreRegular { .. } | RollbackKind::RestoreSymlink { .. } => {
                RestoreFileAction::Restore
            }
        };
        let is_credential = matches!(
            classify_path(&target.path, &[]),
            SensitivityClass::CredentialFile { .. } | SensitivityClass::DetectedSecret { .. }
        );
        applied_files.push(RestorePreviewFile {
            path: target.path.clone(),
            action,
            is_credential,
        });
    }

    Ok(applied_files)
}

/// Restores the latest `PreRestore` safety snapshot using the same two-phase safety flow.
///
/// # Errors
///
/// Returns [`CasError::NoPreRestoreSnapshot`] if none exists, or any error from
/// [`preview_restore`] / [`apply_restore`].
pub fn undo_latest_restore<F: SafeFs>(
    store: &FlatCasStore,
    fs: &F,
    target_root: &VerifiedRoot,
    now_unix: i64,
    include_credentials: bool,
) -> Result<RestoreApplied, CasError> {
    let target_id =
        find_latest_pre_restore_snapshot(store, fs)?.ok_or(CasError::NoPreRestoreSnapshot)?;
    let (plan, preview) = preview_restore(
        store,
        fs,
        target_root,
        &target_id,
        now_unix,
        include_credentials,
    )?;
    apply_restore(
        store,
        fs,
        target_root,
        plan,
        &preview.confirm_token,
        now_unix,
        include_credentials,
    )
}

enum LiveEntryState {
    Absent,
    Regular {
        bytes: Zeroizing<Vec<u8>>,
        mode: u32,
        mtime_unix: i64,
        digest: BlobDigest,
    },
    Symlink {
        target: String,
        mode: u32,
        mtime_unix: i64,
    },
}

impl LiveEntryState {
    fn to_fingerprint_item(
        &self,
        path: &CanonicalRelPath,
    ) -> (CaseFoldKey, EntryKind, Option<BlobDigest>) {
        match self {
            Self::Absent => (path.case_fold_key(), EntryKind::Regular, None),
            Self::Regular { digest, .. } => {
                (path.case_fold_key(), EntryKind::Regular, Some(*digest))
            }
            Self::Symlink { target, .. } => (
                path.case_fold_key(),
                EntryKind::Symlink {
                    target: target.clone(),
                },
                None,
            ),
        }
    }
}

enum RollbackKind {
    Remove,
    RestoreRegular { digest: BlobDigest, mode: u32 },
    RestoreSymlink { target: String },
}

fn read_live_entry<F: SafeFs>(
    fs: &F,
    root: &VerifiedRoot,
    path: &CanonicalRelPath,
) -> Result<LiveEntryState, CasError> {
    let meta = match fs.metadata(root, path) {
        Ok(m) => m,
        Err(FsError::NotFound) => return Ok(LiveEntryState::Absent),
        Err(err) => return Err(CasError::Fs(err)),
    };

    match meta.kind {
        EntryKind::Regular => {
            let bytes = Zeroizing::new(fs.read_file(root, path)?);
            let digest = sha256_bytes(&bytes);
            Ok(LiveEntryState::Regular {
                bytes,
                mode: meta.mode,
                mtime_unix: meta.mtime_unix,
                digest,
            })
        }
        EntryKind::Symlink { .. } => {
            let target = fs.read_link(root, path)?;
            Ok(LiveEntryState::Symlink {
                target,
                mode: meta.mode,
                mtime_unix: meta.mtime_unix,
            })
        }
    }
}

fn apply_single_target<F: SafeFs>(
    fs: &F,
    root: &VerifiedRoot,
    target: &RestoreTarget,
    payload: Option<&[u8]>,
) -> Result<(), CasError> {
    if let Some(parent) = target.path.parent() {
        let parent_rel = CanonicalRelPath::parse(parent).map_err(CoreError::from)?;
        fs.ensure_private_dir(root, Some(&parent_rel))?;
    }

    match &target.kind {
        EntryKind::Regular => {
            let data = payload.ok_or(CasError::MissingBlobDigest)?;
            fs.write_atomic(root, &target.path, data, target.mode)?;
        }
        EntryKind::Symlink {
            target: link_target,
        } => {
            // Validate before removing the existing entry so rejected targets never delete live files.
            validate_relative_symlink_target(&target.path, link_target)
                .map_err(|_| CasError::Fs(FsError::SymlinkRefused))?;
            match fs.remove_file(root, &target.path) {
                Ok(()) | Err(FsError::NotFound) => {}
                Err(err) => return Err(CasError::Fs(err)),
            }
            fs.create_symlink_relative(root, &target.path, link_target)?;
        }
    }
    Ok(())
}

fn rollback_touched<F: SafeFs>(
    store: &FlatCasStore,
    fs: &F,
    root: &VerifiedRoot,
    rollback_entries: &[(CanonicalRelPath, RollbackKind)],
    touched_indices: &[usize],
) -> Result<(), CasError> {
    for &idx in touched_indices.iter().rev() {
        let (path, kind) = &rollback_entries[idx];
        match kind {
            RollbackKind::Remove => match fs.remove_file(root, path) {
                Ok(()) | Err(FsError::NotFound) => {}
                Err(err) => return Err(CasError::Fs(err)),
            },
            RollbackKind::RestoreRegular { digest, mode } => {
                let bytes = Zeroizing::new(store.get_blob_verified(fs, digest)?);
                fs.write_atomic(root, path, bytes.as_slice(), *mode)?;
            }
            RollbackKind::RestoreSymlink { target } => {
                validate_relative_symlink_target(path, target)
                    .map_err(|_| CasError::Fs(FsError::SymlinkRefused))?;
                match fs.remove_file(root, path) {
                    Ok(()) | Err(FsError::NotFound) => {}
                    Err(err) => return Err(CasError::Fs(err)),
                }
                fs.create_symlink_relative(root, path, target)?;
            }
        }
    }
    Ok(())
}

/// Finds the newest [`SnapshotReason::PreRestore`] manifest ID by paging history.
///
/// # Errors
///
/// Returns [`CasError`] if reading or parsing manifests fails.
pub fn find_latest_pre_restore_snapshot<F: SafeFs>(
    store: &FlatCasStore,
    fs: &F,
) -> Result<Option<SnapshotId>, CasError> {
    let mut cursor: Option<String> = None;
    loop {
        let page = store.list_manifests(fs, UNDO_PAGE_LIMIT, cursor.as_deref())?;
        if let Some(found) = page
            .manifests
            .into_iter()
            .find(|m| m.reason == SnapshotReason::PreRestore)
        {
            return Ok(Some(found.snapshot_id));
        }
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => return Ok(None),
        }
    }
}

fn compute_restore_token_digest(
    snapshot_id: &SnapshotId,
    now_unix: i64,
    live_fingerprint: &BlobDigest,
) -> BlobDigest {
    let mut hasher = Sha256::new();
    hasher.update(snapshot_id.as_str().as_bytes());
    hasher.update(now_unix.to_le_bytes());
    hasher.update(live_fingerprint.as_bytes());
    let raw: [u8; 32] = hasher.finalize().into();
    BlobDigest::sha256(raw)
}

/// Howard Hinnant's civil-from-days algorithm converting Unix seconds to UTC parts.
fn unix_to_utc_parts(unix_seconds: i64) -> Result<(u32, u32, u32, u32, u32, u32), CasError> {
    if unix_seconds < 0 {
        return Err(CasError::TimestampOutOfRange { unix_seconds });
    }
    let days = unix_seconds.div_euclid(86_400);
    let secs_of_day = unix_seconds.rem_euclid(86_400);

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);

    if !(1970..=9999).contains(&year) {
        return Err(CasError::TimestampOutOfRange { unix_seconds });
    }

    let year_u32 =
        u32::try_from(year).map_err(|_| CasError::TimestampOutOfRange { unix_seconds })?;
    let month_u32 = u32::try_from(m).map_err(|_| CasError::TimestampOutOfRange { unix_seconds })?;
    let day_u32 = u32::try_from(d).map_err(|_| CasError::TimestampOutOfRange { unix_seconds })?;
    let hour = u32::try_from(secs_of_day / 3_600)
        .map_err(|_| CasError::TimestampOutOfRange { unix_seconds })?;
    let minute = u32::try_from((secs_of_day % 3_600) / 60)
        .map_err(|_| CasError::TimestampOutOfRange { unix_seconds })?;
    let second = u32::try_from(secs_of_day % 60)
        .map_err(|_| CasError::TimestampOutOfRange { unix_seconds })?;

    Ok((year_u32, month_u32, day_u32, hour, minute, second))
}
