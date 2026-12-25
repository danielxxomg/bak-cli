//! Pure domain layer for `bak` v2.
//!
//! This crate owns validated domain newtypes, three-tier credential classification
//! policies, embedded harness definitions, type-state safety machines, and the
//! three real port traits ([`SafeFs`], [`Scheduler`], [`BundleCipher`]).
//! It performs zero filesystem, environment, process, network, CLI, or async I/O.

pub mod agents;
pub mod config;
pub mod error;
pub mod plans;
pub mod policy;
pub mod ports;
pub mod types;

pub use agents::{HARNESS_SPECS, HarnessRoot, HarnessSpec, OsPlatform, RootKind, find_harness};
pub use config::{AppConfig, MAX_DEBOUNCE_SECONDS, SymlinkPolicy};
pub use error::{
    CipherError, ConfigError, CoreError, DigestError, ExportError, FsError, ImportError, PathError,
    RestoreError, SchedulerError, SlugError, SnapshotIdError,
};
pub use plans::{
    CleanScanProof, Confirmed, CredentialExportAck, DryRun, ExportEntry, ExportPlan, ImportBundle,
    ImportLimits, Planned, RawImportEntry, RestorePlan, RestoreTarget, Sealed, SealedExportPayload,
    SecretsExcluded, SecretsIncluded, SkippedExportEntry, Unsealed, Untrusted, Verified,
    VerifiedImportEntry, validate_relative_symlink_target,
};
pub use policy::{
    SkipDecision, classify_path, is_omarchy_stock_symlink, is_rotating_auth,
    is_volatile_debounce_target, should_skip_snapshot,
};
pub use ports::{
    BundleCipher, DecryptionSpec, DirEntry, EncryptionSpec, LockGuard, SafeFs, ScheduleInterval,
    ScheduleStatus, Scheduler,
};
pub use types::{
    BlobDigest, CanonicalRelPath, CaseFoldKey, DiffStatus, EntryKind, EntryMeta, HashAlgorithm,
    ManifestEntry, ProfileSlug, RestoreToken, SecretBytes, SensitivityClass, SnapshotId,
    SnapshotManifest, SnapshotReason, VerifiedRoot, mask_secret,
};

/// Workspace package version exposed for diagnostics and wire envelopes.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::VERSION;

    #[test]
    fn version_should_be_non_empty() {
        assert_ne!(VERSION, "");
    }
}
