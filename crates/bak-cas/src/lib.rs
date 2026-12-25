//! Content-addressed storage, manifest persistence, unified diffs, and local
//! snapshot/restore operations for `bak` v2.

pub mod config_io;
pub mod diff;
pub mod error;
pub mod ops;
pub mod store;

pub use bak_core::VERSION;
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
    format_rfc3339_utc, format_utc_timestamp, preview_restore, sha256_bytes, undo_latest_restore,
};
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
