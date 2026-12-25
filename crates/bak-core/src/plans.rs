//! Type-state safety machines for restore, export, and import operations.
//!
//! Invalid transitions fail at compile time:
//! - [`RestorePlan<DryRun>`] cannot expose `safety_snapshot()` or `into_apply_targets()`.
//! - [`ExportPlan<SecretsIncluded, Unsealed>`] cannot call `into_plain_dir_plan()` or
//!   `into_sealed_payload()`.
//!
//! ```compile_fail
//! use bak_core::{
//!     BlobDigest, CanonicalRelPath, EntryKind, RestorePlan, RestoreTarget, RestoreToken,
//!     SnapshotId,
//! };
//!
//! let id = SnapshotId::parse("snap_20261225T052710Z_01234567").unwrap();
//! let target = RestoreTarget {
//!     path: CanonicalRelPath::parse(".claude/settings.json").unwrap(),
//!     kind: EntryKind::Regular,
//!     digest: Some(BlobDigest::sha256([1; 32])),
//!     mode: 0o600,
//! };
//! let fp = BlobDigest::sha256([2; 32]);
//! let token = RestoreToken::from_digest(&fp, 9_999, fp);
//! let dry_run = RestorePlan::new(id, vec![target]).unwrap().mark_previewed(token, fp);
//! let _ = dry_run.safety_snapshot();
//! ```
//!
//! ```compile_fail
//! use bak_core::{
//!     CleanScanProof, CredentialExportAck, ExportPlan, SnapshotId,
//! };
//!
//! let id = SnapshotId::parse("snap_20261225T052710Z_01234567").unwrap();
//! let ack = CredentialExportAck::from_explicit_flags(true, true).unwrap();
//! let plan = ExportPlan::new_excluding_credentials(id, vec![]).include_credentials(ack, vec![]);
//! let proof = CleanScanProof::from_zero_hits(0).unwrap();
//! let _ = plan.into_plain_dir_plan(proof);
//! ```
//!
//! ```compile_fail
//! use bak_core::{CredentialExportAck, ExportPlan, SnapshotId};
//!
//! let id = SnapshotId::parse("snap_20261225T052710Z_01234567").unwrap();
//! let ack = CredentialExportAck::from_explicit_flags(true, true).unwrap();
//! let plan = ExportPlan::new_excluding_credentials(id, vec![]).include_credentials(ack, vec![]);
//! let _ = plan.into_sealed_payload();
//! ```

use std::borrow::Cow;
use std::collections::HashSet;
use std::marker::PhantomData;

use crate::error::{ExportError, ImportError, RestoreError};
use crate::policy::classify_path;
use crate::ports::EncryptionSpec;
use crate::types::{
    BlobDigest, CanonicalRelPath, CaseFoldKey, EntryKind, EntryMeta, RestoreToken,
    SensitivityClass, SnapshotId, has_drive_prefix,
};

/// Restore plan state before dry-run preview.
#[derive(Debug)]
pub struct Planned;

/// Restore plan state after previewing live state and issuing a [`RestoreToken`].
#[derive(Debug)]
pub struct DryRun {
    token: RestoreToken,
    live_fingerprint: BlobDigest,
}

/// Restore plan state after verifying token, drift, and safety snapshot coverage.
#[derive(Debug)]
pub struct Confirmed {
    safety_snapshot: SnapshotId,
}

/// Target file or symlink scheduled for restoration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreTarget {
    /// Destination relative path under a verified root.
    pub path: CanonicalRelPath,
    /// Entry kind to materialize (regular file or relative symlink).
    pub kind: EntryKind,
    /// Content digest for regular files.
    pub digest: Option<BlobDigest>,
    /// File mode to apply before content is committed.
    pub mode: u32,
}

/// Type-state machine ensuring restore operations cannot skip preview, drift check,
/// or a 100%-covered pre-restore safety snapshot.
#[derive(Debug)]
pub struct RestorePlan<State> {
    snapshot_id: SnapshotId,
    targets: Vec<RestoreTarget>,
    state: State,
}

impl RestorePlan<Planned> {
    /// Creates a new planned restore after rejecting empty, excluded, or duplicate targets.
    ///
    /// # Errors
    ///
    /// Returns [`RestoreError`] if `targets` is empty, touches Tier-0 excluded paths,
    /// or contains case-folded duplicates.
    pub fn new(snapshot_id: SnapshotId, targets: Vec<RestoreTarget>) -> Result<Self, RestoreError> {
        if targets.is_empty() {
            return Err(RestoreError::EmptyPlan);
        }
        let mut seen = HashSet::with_capacity(targets.len());
        for target in &targets {
            if matches!(
                classify_path(&target.path, &[]),
                SensitivityClass::AlwaysExcluded { .. }
            ) {
                return Err(RestoreError::ExcludedTarget);
            }
            if !seen.insert(target.path.case_fold_key()) {
                return Err(RestoreError::DuplicateTarget);
            }
        }
        Ok(Self {
            snapshot_id,
            targets,
            state: Planned,
        })
    }

    /// Transitions a planned restore to [`DryRun`] after capturing a live fingerprint and token.
    #[must_use]
    pub fn mark_previewed(
        self,
        token: RestoreToken,
        live_fingerprint: BlobDigest,
    ) -> RestorePlan<DryRun> {
        RestorePlan {
            snapshot_id: self.snapshot_id,
            targets: self.targets,
            state: DryRun {
                token,
                live_fingerprint,
            },
        }
    }
}

impl<State> RestorePlan<State> {
    /// Returns the source snapshot identifier being restored.
    #[must_use]
    pub const fn snapshot_id(&self) -> &SnapshotId {
        &self.snapshot_id
    }

    /// Returns the validated restore targets.
    #[must_use]
    pub fn targets(&self) -> &[RestoreTarget] {
        &self.targets
    }
}

impl RestorePlan<DryRun> {
    /// Returns the preview token required to confirm this restore.
    #[must_use]
    pub const fn token(&self) -> &RestoreToken {
        &self.state.token
    }

    /// Verifies expiry, token match, live drift, and safety snapshot coverage before confirming.
    ///
    /// # Errors
    ///
    /// Returns [`RestoreError::TokenExpired`], [`RestoreError::TokenMismatch`],
    /// [`RestoreError::DriftConflict`], or [`RestoreError::IncompleteSafetySnapshot`].
    pub fn confirm(
        self,
        provided_token: &str,
        current_live_fingerprint: &BlobDigest,
        now_unix: i64,
        safety_snapshot: SnapshotId,
        covered_keys: &[CaseFoldKey],
    ) -> Result<RestorePlan<Confirmed>, RestoreError> {
        if self.state.token.is_expired(now_unix) {
            return Err(RestoreError::TokenExpired);
        }
        if !self.state.token.matches(provided_token) {
            return Err(RestoreError::TokenMismatch);
        }
        if &self.state.live_fingerprint != current_live_fingerprint {
            return Err(RestoreError::DriftConflict);
        }
        let covered: HashSet<&CaseFoldKey> = covered_keys.iter().collect();
        let missing = self
            .targets
            .iter()
            .filter(|target| !covered.contains(&target.path.case_fold_key()))
            .count();
        if missing > 0 {
            return Err(RestoreError::IncompleteSafetySnapshot { missing });
        }
        Ok(RestorePlan {
            snapshot_id: self.snapshot_id,
            targets: self.targets,
            state: Confirmed { safety_snapshot },
        })
    }
}

impl RestorePlan<Confirmed> {
    /// Returns the verified pre-restore safety snapshot identifier.
    #[must_use]
    pub const fn safety_snapshot(&self) -> &SnapshotId {
        &self.state.safety_snapshot
    }

    /// Returns the exact target set covered by the pre-restore safety snapshot for rollback.
    #[must_use]
    pub fn rollback_targets(&self) -> &[RestoreTarget] {
        &self.targets
    }

    /// Consumes the confirmed plan, yielding `(safety_snapshot, targets)` for atomic apply.
    #[must_use]
    pub fn into_apply_targets(self) -> (SnapshotId, Vec<RestoreTarget>) {
        (self.state.safety_snapshot, self.targets)
    }
}

/// Export secret-state marker: credentials stripped.
#[derive(Debug)]
pub struct SecretsExcluded;

/// Export secret-state marker: Tier-1 credentials explicitly opted in.
#[derive(Debug)]
pub struct SecretsIncluded {
    _ack: CredentialExportAck,
}

/// Export encryption-state marker: not yet sealed with `age`.
#[derive(Debug)]
pub struct Unsealed;

/// Export encryption-state marker: sealed with an [`EncryptionSpec`].
#[derive(Debug)]
pub struct Sealed {
    spec: EncryptionSpec,
}

/// Private proof token constructible only from explicit CLI include + confirm flags.
#[derive(Debug)]
pub struct CredentialExportAck(());

impl CredentialExportAck {
    /// Validates the double-lock export confirmation flags.
    ///
    /// Never construct this from `AppConfig::include_credentials` alone.
    ///
    /// # Errors
    ///
    /// Returns [`ExportError::CredentialsNotConfirmed`] unless both flags are `true`.
    pub fn from_explicit_flags(
        include_flag: bool,
        confirm_flag: bool,
    ) -> Result<Self, ExportError> {
        if include_flag && confirm_flag {
            Ok(Self(()))
        } else {
            Err(ExportError::CredentialsNotConfirmed)
        }
    }
}

/// Private proof token verifying that an export secret scan reported zero hits.
#[derive(Debug)]
pub struct CleanScanProof(());

impl CleanScanProof {
    /// Creates a clean-scan proof only when `hit_count == 0`.
    ///
    /// # Errors
    ///
    /// Returns [`ExportError::SecretsDetected`] if any secret hits were found.
    pub fn from_zero_hits(hit_count: usize) -> Result<Self, ExportError> {
        if hit_count == 0 {
            Ok(Self(()))
        } else {
            Err(ExportError::SecretsDetected { hit_count })
        }
    }
}

/// Entry staged inside an [`ExportPlan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportEntry {
    /// Canonical relative path inside the export archive.
    pub path: CanonicalRelPath,
    /// Captured entry metadata.
    pub meta: EntryMeta,
    /// Sensitivity classification at export time.
    pub sensitivity: SensitivityClass,
}

/// Metadata record for an entry skipped during export (never contains secret bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedExportEntry {
    /// Relative path omitted from the bundle.
    pub path: CanonicalRelPath,
    /// Policy rule that omitted the entry.
    pub rule: Cow<'static, str>,
}

/// Finalized payload handed to `bak-cas` for streaming encrypted export.
#[derive(Debug)]
pub struct SealedExportPayload {
    /// Source snapshot identifier.
    pub snapshot_id: SnapshotId,
    /// Entries approved for encrypted archival.
    pub entries: Vec<ExportEntry>,
    /// Entries stripped by policy (names and rules only).
    pub skipped_credentials: Vec<SkippedExportEntry>,
    /// Encryption specification used to seal the stream.
    pub spec: EncryptionSpec,
    /// Whether any Tier-1 credential or detected-secret entry is included.
    pub contains_credentials: bool,
}

/// Type-state export builder making unencrypted credential export unrepresentable.
#[derive(Debug)]
pub struct ExportPlan<S, E> {
    snapshot_id: SnapshotId,
    entries: Vec<ExportEntry>,
    skipped_credentials: Vec<SkippedExportEntry>,
    encrypt_state: E,
    _secret_state: PhantomData<S>,
}

impl ExportPlan<SecretsExcluded, Unsealed> {
    /// Creates a default export plan that strips all Tier-0 and Tier-1 entries.
    #[must_use]
    pub fn new_excluding_credentials(snapshot_id: SnapshotId, entries: Vec<ExportEntry>) -> Self {
        let mut kept = Vec::with_capacity(entries.len());
        let mut skipped = Vec::new();
        for entry in entries {
            let class = effective_sensitivity(&entry.path, &entry.sensitivity);
            match class {
                SensitivityClass::Clean => kept.push(entry),
                SensitivityClass::AlwaysExcluded { rule }
                | SensitivityClass::CredentialFile { rule }
                | SensitivityClass::DetectedSecret { rule } => {
                    skipped.push(SkippedExportEntry {
                        path: entry.path,
                        rule,
                    });
                }
            }
        }
        Self {
            snapshot_id,
            entries: kept,
            skipped_credentials: skipped,
            encrypt_state: Unsealed,
            _secret_state: PhantomData,
        }
    }

    /// Rebuilds the plan to include Tier-1 credentials using an explicit double-lock acknowledgement.
    ///
    /// Tier-0 always-excluded entries remain stripped even when opted in.
    #[must_use]
    pub fn include_credentials(
        self,
        ack: CredentialExportAck,
        all_entries: Vec<ExportEntry>,
    ) -> ExportPlan<SecretsIncluded, Unsealed> {
        let mut kept = Vec::with_capacity(all_entries.len());
        let mut skipped = Vec::new();
        for entry in all_entries {
            match effective_sensitivity(&entry.path, &entry.sensitivity) {
                SensitivityClass::AlwaysExcluded { rule } => {
                    skipped.push(SkippedExportEntry {
                        path: entry.path,
                        rule,
                    });
                }
                SensitivityClass::Clean
                | SensitivityClass::CredentialFile { .. }
                | SensitivityClass::DetectedSecret { .. } => kept.push(entry),
            }
        }
        ExportPlan {
            snapshot_id: self.snapshot_id,
            entries: kept,
            skipped_credentials: skipped,
            encrypt_state: Unsealed,
            _secret_state: PhantomData::<SecretsIncluded>,
        }
        .with_ack(ack)
    }

    /// Releases clean entries for plain-directory export after verifying zero scanner hits.
    #[must_use]
    pub fn into_plain_dir_plan(self, _clean_proof: CleanScanProof) -> Vec<ExportEntry> {
        self.entries
    }
}

impl ExportPlan<SecretsIncluded, Unsealed> {
    const fn with_ack(self, _ack: CredentialExportAck) -> Self {
        self
    }
}

impl<S> ExportPlan<S, Unsealed> {
    /// Transitions any export plan into the [`Sealed`] state with mandatory encryption parameters.
    #[must_use]
    pub fn seal_with(self, spec: EncryptionSpec) -> ExportPlan<S, Sealed> {
        ExportPlan {
            snapshot_id: self.snapshot_id,
            entries: self.entries,
            skipped_credentials: self.skipped_credentials,
            encrypt_state: Sealed { spec },
            _secret_state: PhantomData,
        }
    }
}

impl<S> ExportPlan<S, Sealed> {
    /// Consumes a sealed plan and returns the payload for streaming encrypted writing.
    #[must_use]
    pub fn into_sealed_payload(self) -> SealedExportPayload {
        let contains_credentials = self.entries.iter().any(|entry| {
            matches!(
                effective_sensitivity(&entry.path, &entry.sensitivity),
                SensitivityClass::CredentialFile { .. } | SensitivityClass::DetectedSecret { .. }
            )
        });
        SealedExportPayload {
            snapshot_id: self.snapshot_id,
            entries: self.entries,
            skipped_credentials: self.skipped_credentials,
            spec: self.encrypt_state.spec,
            contains_credentials,
        }
    }
}

impl<S, E> ExportPlan<S, E> {
    /// Returns the source snapshot identifier.
    #[must_use]
    pub const fn snapshot_id(&self) -> &SnapshotId {
        &self.snapshot_id
    }

    /// Returns metadata of entries omitted by policy (never secret bytes).
    #[must_use]
    pub fn skipped_credentials(&self) -> &[SkippedExportEntry] {
        &self.skipped_credentials
    }
}

/// Import state marker before archive safety verification.
#[derive(Debug)]
pub struct Untrusted;

/// Import state marker after enforcing caps, path normalization, symlink confinement,
/// and credential opt-in checks.
#[derive(Debug)]
pub struct Verified {
    entries: Vec<VerifiedImportEntry>,
    contains_credentials: bool,
}

/// Hard resource caps enforced when verifying an untrusted import bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportLimits {
    /// Maximum number of entries allowed in a bundle.
    pub max_entries: usize,
    /// Maximum combined uncompressed bytes across all entries.
    pub max_total_bytes: u64,
    /// Maximum uncompressed byte length of any single entry.
    pub max_file_bytes: u64,
}

impl Default for ImportLimits {
    fn default() -> Self {
        Self {
            max_entries: 10_000,
            max_total_bytes: 512 * 1024 * 1024,
            max_file_bytes: 64 * 1024 * 1024,
        }
    }
}

/// Unvalidated archive entry handed to [`ImportBundle<Untrusted>::verify`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawImportEntry {
    /// Raw archive path string before validation.
    pub raw_path: String,
    /// Uncompressed entry size in bytes.
    pub size: u64,
    /// Entry POSIX mode bits.
    pub mode: u32,
    /// Modification time in Unix seconds.
    pub mtime_unix: i64,
    /// Entry kind (regular file or raw symlink target).
    pub kind: EntryKind,
    /// Optional content digest.
    pub digest: Option<BlobDigest>,
}

/// Validated archive entry produced by [`ImportBundle<Untrusted>::verify`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedImportEntry {
    /// Canonical relative path verified against traversal and device-name rules.
    pub path: CanonicalRelPath,
    /// Entry metadata.
    pub meta: EntryMeta,
    /// Sensitivity classification derived from path rules.
    pub sensitivity: SensitivityClass,
}

/// Type-state wrapper guarding import verification prior to restoration.
#[derive(Debug)]
pub struct ImportBundle<State> {
    snapshot_id: SnapshotId,
    state: State,
}

impl ImportBundle<Untrusted> {
    /// Wraps an untrusted bundle identifier pending verification.
    #[must_use]
    pub const fn new(snapshot_id: SnapshotId) -> Self {
        Self {
            snapshot_id,
            state: Untrusted,
        }
    }

    /// Validates resource limits, paths, symlink confinement, and credential opt-in policy.
    ///
    /// # Errors
    ///
    /// Returns [`ImportError`] if any cap, path, symlink, exclusion, or credential rule fails.
    pub fn verify(
        self,
        limits: &ImportLimits,
        entries: Vec<RawImportEntry>,
        include_credentials: bool,
    ) -> Result<ImportBundle<Verified>, ImportError> {
        if entries.len() > limits.max_entries {
            return Err(ImportError::TooManyEntries {
                actual: entries.len(),
                limit: limits.max_entries,
            });
        }

        let mut total_bytes = 0u64;
        let mut seen = HashSet::with_capacity(entries.len());
        let mut verified = Vec::with_capacity(entries.len());
        let mut contains_credentials = false;

        for raw in entries {
            if raw.size > limits.max_file_bytes {
                return Err(ImportError::FileSizeExceeded {
                    actual: raw.size,
                    limit: limits.max_file_bytes,
                });
            }
            total_bytes = total_bytes
                .checked_add(raw.size)
                .filter(|&sum| sum <= limits.max_total_bytes)
                .ok_or(ImportError::TotalSizeExceeded {
                    limit: limits.max_total_bytes,
                })?;

            let path = CanonicalRelPath::parse(&raw.raw_path).map_err(ImportError::InvalidPath)?;
            if !seen.insert(path.case_fold_key()) {
                return Err(ImportError::DuplicatePath);
            }
            if let EntryKind::Symlink { ref target } = raw.kind {
                validate_relative_symlink_target(&path, target)?;
            }

            let sensitivity = classify_path(&path, &[]);
            match sensitivity {
                SensitivityClass::AlwaysExcluded { .. } => {
                    return Err(ImportError::AlwaysExcludedEntry);
                }
                SensitivityClass::CredentialFile { .. }
                | SensitivityClass::DetectedSecret { .. } => {
                    if !include_credentials {
                        return Err(ImportError::CredentialsRequireOptIn);
                    }
                    contains_credentials = true;
                }
                SensitivityClass::Clean => {}
            }

            verified.push(VerifiedImportEntry {
                path,
                meta: EntryMeta {
                    size: raw.size,
                    mode: raw.mode,
                    mtime_unix: raw.mtime_unix,
                    kind: raw.kind,
                    digest: raw.digest,
                },
                sensitivity,
            });
        }

        Ok(ImportBundle {
            snapshot_id: self.snapshot_id,
            state: Verified {
                entries: verified,
                contains_credentials,
            },
        })
    }
}

impl ImportBundle<Verified> {
    /// Returns the bundle's snapshot identifier.
    #[must_use]
    pub const fn snapshot_id(&self) -> &SnapshotId {
        &self.snapshot_id
    }

    /// Returns the verified bundle entries.
    #[must_use]
    pub fn entries(&self) -> &[VerifiedImportEntry] {
        &self.state.entries
    }

    /// Returns `true` if any verified entry is classified as a credential.
    #[must_use]
    pub const fn contains_credentials(&self) -> bool {
        self.state.contains_credentials
    }

    /// Converts a verified bundle into a [`RestorePlan<Planned>`] (still requires preview + confirm).
    ///
    /// # Errors
    ///
    /// Returns [`RestoreError`] if the verified bundle has zero entries or invalid targets.
    pub fn into_restore_plan(self) -> Result<RestorePlan<Planned>, RestoreError> {
        let targets = self
            .state
            .entries
            .into_iter()
            .map(|entry| RestoreTarget {
                path: entry.path,
                kind: entry.meta.kind,
                digest: entry.meta.digest,
                mode: entry.meta.mode,
            })
            .collect();
        RestorePlan::new(self.snapshot_id, targets)
    }
}

fn effective_sensitivity(path: &CanonicalRelPath, declared: &SensitivityClass) -> SensitivityClass {
    let by_path = classify_path(path, &[]);
    if matches!(by_path, SensitivityClass::AlwaysExcluded { .. }) {
        return by_path;
    }
    if !matches!(declared, SensitivityClass::Clean) {
        return declared.clone();
    }
    by_path
}

/// Validates that `target` is a strictly relative symlink staying within the root
/// when resolved lexically from `link_path`'s parent directory.
///
/// # Errors
///
/// Returns [`ImportError::EscapingSymlink`] when `target` is empty, contains control
/// characters, starts with `/` or `\` or a drive prefix, or traverses above the root.
pub fn validate_relative_symlink_target(
    link_path: &CanonicalRelPath,
    target: &str,
) -> Result<(), ImportError> {
    if target.is_empty()
        || target.chars().any(char::is_control)
        || target.starts_with('/')
        || target.starts_with('\\')
        || has_drive_prefix(target)
    {
        return Err(ImportError::EscapingSymlink);
    }

    let normalized = target.replace('\\', "/");
    let mut depth = link_path
        .parent()
        .map_or(0usize, |parent| parent.split('/').count());

    for segment in normalized.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                depth = depth.checked_sub(1).ok_or(ImportError::EscapingSymlink)?;
            }
            _ => {
                depth += 1;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::SecretBytes;

    fn snap_id() -> SnapshotId {
        SnapshotId::parse("snap_20261225T052710Z_01234567").unwrap()
    }

    fn target(raw: &str) -> RestoreTarget {
        RestoreTarget {
            path: CanonicalRelPath::parse(raw).unwrap(),
            kind: EntryKind::Regular,
            digest: Some(BlobDigest::sha256([1; 32])),
            mode: 0o600,
        }
    }

    fn export_entry(raw: &str, sensitivity: SensitivityClass) -> ExportEntry {
        ExportEntry {
            path: CanonicalRelPath::parse(raw).unwrap(),
            meta: EntryMeta {
                size: 4,
                mode: 0o600,
                mtime_unix: 10,
                kind: EntryKind::Regular,
                digest: Some(BlobDigest::sha256([3; 32])),
            },
            sensitivity,
        }
    }

    #[test]
    fn restore_plan_should_confirm_only_when_token_drift_and_coverage_match()
    -> Result<(), RestoreError> {
        let tgt = target(".claude/settings.json");
        let covered = vec![tgt.path.case_fold_key()];
        let fp = BlobDigest::sha256([7; 32]);
        let token = RestoreToken::from_digest(&BlobDigest::sha256([9; 32]), 500, fp);
        let tok_str = token.as_str().to_owned();
        let safety = SnapshotId::parse("snap_20261225T052711Z_fedcba98").unwrap();

        let confirmed = RestorePlan::new(snap_id(), vec![tgt])?
            .mark_previewed(token, fp)
            .confirm(&tok_str, &fp, 499, safety.clone(), &covered)?;

        assert_eq!(confirmed.safety_snapshot(), &safety);
        assert_eq!(confirmed.rollback_targets().len(), 1);
        let (out_safety, out_targets) = confirmed.into_apply_targets();
        assert_eq!(out_safety, safety);
        assert_eq!(out_targets.len(), 1);
        Ok(())
    }

    #[test]
    fn restore_plan_should_reject_empty_excluded_and_duplicate_targets() {
        assert_eq!(
            RestorePlan::new(snap_id(), vec![]).unwrap_err(),
            RestoreError::EmptyPlan
        );
        assert_eq!(
            RestorePlan::new(snap_id(), vec![target(".ssh/id_ed25519")]).unwrap_err(),
            RestoreError::ExcludedTarget
        );
        assert_eq!(
            RestorePlan::new(
                snap_id(),
                vec![
                    target(".claude/settings.json"),
                    target(".CLAUDE/SETTINGS.JSON")
                ]
            )
            .unwrap_err(),
            RestoreError::DuplicateTarget
        );
    }

    #[test]
    fn restore_plan_should_reject_expired_mismatch_drift_and_incomplete_snapshot() {
        let tgt = target(".claude/settings.json");
        let fp = BlobDigest::sha256([7; 32]);
        let other_fp = BlobDigest::sha256([8; 32]);
        let safety = SnapshotId::parse("snap_20261225T052711Z_fedcba98").unwrap();
        let covered = vec![tgt.path.case_fold_key()];

        let make = || {
            let token = RestoreToken::from_digest(&BlobDigest::sha256([9; 32]), 500, fp);
            let s = token.as_str().to_owned();
            (
                RestorePlan::new(snap_id(), vec![tgt.clone()])
                    .unwrap()
                    .mark_previewed(token, fp),
                s,
            )
        };

        let (plan, tok) = make();
        assert_eq!(
            plan.confirm(&tok, &fp, 500, safety.clone(), &covered)
                .unwrap_err(),
            RestoreError::TokenExpired
        );
        let (plan, _) = make();
        assert_eq!(
            plan.confirm("ctok_0000000000000000", &fp, 100, safety.clone(), &covered)
                .unwrap_err(),
            RestoreError::TokenMismatch
        );
        let (plan, tok) = make();
        assert_eq!(
            plan.confirm(&tok, &other_fp, 100, safety.clone(), &covered)
                .unwrap_err(),
            RestoreError::DriftConflict
        );
        let (plan, tok) = make();
        assert_eq!(
            plan.confirm(&tok, &fp, 100, safety, &[]).unwrap_err(),
            RestoreError::IncompleteSafetySnapshot { missing: 1 }
        );
    }

    #[test]
    fn export_plan_should_enforce_double_lock_clean_proof_and_tier0_strip()
    -> Result<(), ExportError> {
        assert_eq!(
            CredentialExportAck::from_explicit_flags(true, false).unwrap_err(),
            ExportError::CredentialsNotConfirmed
        );
        assert_eq!(
            CredentialExportAck::from_explicit_flags(false, true).unwrap_err(),
            ExportError::CredentialsNotConfirmed
        );
        assert_eq!(
            CleanScanProof::from_zero_hits(2).unwrap_err(),
            ExportError::SecretsDetected { hit_count: 2 }
        );

        let all = vec![
            export_entry(".claude/settings.json", SensitivityClass::Clean),
            export_entry(
                ".claude/.credentials.json",
                SensitivityClass::CredentialFile {
                    rule: Cow::Borrowed("claude-credentials-json"),
                },
            ),
            export_entry(".ssh/id_ed25519", SensitivityClass::Clean),
        ];

        let default_plan = ExportPlan::new_excluding_credentials(snap_id(), all.clone());
        assert_eq!(default_plan.skipped_credentials().len(), 2);
        let plain = default_plan.into_plain_dir_plan(CleanScanProof::from_zero_hits(0)?);
        assert_eq!(plain.len(), 1);
        assert_eq!(plain[0].path.as_str(), ".claude/settings.json");

        let ack = CredentialExportAck::from_explicit_flags(true, true)?;
        let sealed = ExportPlan::new_excluding_credentials(snap_id(), all.clone())
            .include_credentials(ack, all)
            .seal_with(EncryptionSpec::Passphrase(SecretBytes::new(
                b"pass".to_vec(),
            )))
            .into_sealed_payload();

        assert!(sealed.contains_credentials);
        assert_eq!(sealed.entries.len(), 2);
        assert_eq!(sealed.skipped_credentials.len(), 1);
        assert_eq!(
            sealed.skipped_credentials[0].path.as_str(),
            ".ssh/id_ed25519"
        );
        Ok(())
    }

    fn raw_import(raw_path: &str, size: u64, kind: EntryKind) -> RawImportEntry {
        RawImportEntry {
            raw_path: raw_path.to_owned(),
            size,
            mode: 0o600,
            mtime_unix: 1,
            kind,
            digest: Some(BlobDigest::sha256([5; 32])),
        }
    }

    #[test]
    fn import_bundle_should_enforce_limits_and_symlink_confinement() {
        let limits = ImportLimits {
            max_entries: 2,
            max_total_bytes: 100,
            max_file_bytes: 60,
        };

        assert!(matches!(
            ImportBundle::new(snap_id()).verify(
                &limits,
                vec![
                    raw_import("a.json", 1, EntryKind::Regular),
                    raw_import("b.json", 1, EntryKind::Regular),
                    raw_import("c.json", 1, EntryKind::Regular),
                ],
                false
            ),
            Err(ImportError::TooManyEntries {
                actual: 3,
                limit: 2
            })
        ));
        assert!(matches!(
            ImportBundle::new(snap_id()).verify(
                &limits,
                vec![raw_import("a.json", 61, EntryKind::Regular)],
                false
            ),
            Err(ImportError::FileSizeExceeded {
                actual: 61,
                limit: 60
            })
        ));
        assert!(matches!(
            ImportBundle::new(snap_id()).verify(
                &limits,
                vec![
                    raw_import("a.json", 55, EntryKind::Regular),
                    raw_import("b.json", 55, EntryKind::Regular),
                ],
                false
            ),
            Err(ImportError::TotalSizeExceeded { limit: 100 })
        ));
        assert!(matches!(
            ImportBundle::new(snap_id()).verify(
                &limits,
                vec![raw_import(
                    "a/link",
                    10,
                    EntryKind::Symlink {
                        target: "../../etc/passwd".to_owned(),
                    }
                )],
                false
            ),
            Err(ImportError::EscapingSymlink)
        ));
        assert!(matches!(
            ImportBundle::new(snap_id()).verify(
                &limits,
                vec![raw_import(
                    "a/link",
                    10,
                    EntryKind::Symlink {
                        target: "/etc/passwd".to_owned(),
                    }
                )],
                false
            ),
            Err(ImportError::EscapingSymlink)
        ));
    }

    #[test]
    fn import_bundle_should_gate_credentials_and_convert_to_restore_plan() {
        let limits = ImportLimits::default();
        assert!(matches!(
            ImportBundle::new(snap_id()).verify(
                &limits,
                vec![raw_import(
                    ".claude/.credentials.json",
                    10,
                    EntryKind::Regular
                )],
                false
            ),
            Err(ImportError::CredentialsRequireOptIn)
        ));
        assert!(matches!(
            ImportBundle::new(snap_id()).verify(
                &limits,
                vec![raw_import(".ssh/id_ed25519", 10, EntryKind::Regular)],
                true
            ),
            Err(ImportError::AlwaysExcludedEntry)
        ));

        let verified = ImportBundle::new(snap_id())
            .verify(
                &limits,
                vec![
                    raw_import(
                        ".claude/skills/link",
                        10,
                        EntryKind::Symlink {
                            target: "../../.agents/skills/foo".to_owned(),
                        },
                    ),
                    raw_import(".claude/.credentials.json", 10, EntryKind::Regular),
                ],
                true,
            )
            .unwrap();
        assert!(verified.contains_credentials());
        assert_eq!(verified.entries().len(), 2);
        let plan = verified.into_restore_plan().unwrap();
        assert_eq!(plan.targets().len(), 2);
    }
}
