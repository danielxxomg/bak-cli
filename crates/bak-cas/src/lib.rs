//! Content-addressed storage, manifest persistence, unified diffs, secret
//! scanning, `age` encryption, and bounded import/export bundles for `bak` v2.

pub mod bundle;
pub mod cipher;
pub mod config_io;
pub mod diff;
pub mod error;
pub mod ops;
pub mod scanner;
pub mod store;

pub use bak_core::VERSION;
pub use bundle::{
    BUNDLE_FORMAT_VERSION, BUNDLE_MAGIC, DEFAULT_MAX_BUNDLE_BYTES, EncryptedBundleMeta,
    ImportedBundle, MAX_BUNDLE_HEADER_BYTES, StagedImportEntry, export_encrypted_bundle,
    export_encrypted_bundle_with_platform, export_plain_dir, import_encrypted_bundle,
    import_encrypted_bundle_bytes,
};
pub use cipher::{AgeCipher, generate_pq_keypair};
pub use config_io::{load_config, save_config};
pub use diff::{
    DEFAULT_DIFF_MAX_LINES, FileDiff, MAX_DIFF_PAYLOAD_BYTES, cap_diff_payload, diff_bytes,
    diff_bytes_with_policy,
};
pub use error::CasError;
pub use ops::{
    DebounceStatus, RESTORE_TOKEN_TTL_SECONDS, RestoreApplied, RestoreFileAction, RestorePreview,
    RestorePreviewFile, SnapshotInputEntry, SnapshotOutcome, SnapshotRequest, apply_restore,
    check_debounce, compute_live_fingerprint, compute_snapshot_id, create_snapshot,
    find_latest_pre_restore_snapshot, format_rfc3339_utc, format_utc_timestamp, preview_restore,
    sha256_bytes, undo_latest_restore,
};
pub use scanner::{LightweightScanner, ScanFinding};
pub use store::{
    DEBOUNCE_REL_PATH, DEFAULT_MAX_BLOB_BYTES, FlatCasStore, GcStats, HISTORY_REL_PATH,
    LOCK_REL_PATH, MANIFEST_FORMAT_VERSION, ManifestPage, PutBlobResult, StoredEntryKind,
    StoredManifest, StoredManifestEntry,
};

#[cfg(test)]
mod tests {
    use super::VERSION;

    #[test]
    fn reexports_core_version() {
        assert_eq!(VERSION, bak_core::VERSION);
    }
}
