//! Typed error definitions for `bak-cas`.
//!
//! All error messages start lowercase, include operation context, and never
//! embed file contents, secrets, tokens, raw usernames, or home paths.

use bak_core::{CipherError, CoreError, FsError};
use thiserror::Error;

/// Unified error type returned by `bak-cas` operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CasError {
    /// Domain validation or state-machine error from `bak-core`.
    #[error(transparent)]
    Core(#[from] CoreError),
    /// Filesystem port failure from [`bak_core::SafeFs`].
    #[error(transparent)]
    Fs(#[from] FsError),
    /// Cipher port failure from [`bak_core::BundleCipher`].
    #[error(transparent)]
    Cipher(#[from] CipherError),
    /// Re-hashed decompressed blob did not match its expected SHA-256 digest.
    #[error("verify blob integrity: sha256 mismatch for {digest_prefix}")]
    IntegrityMismatch {
        /// First 8 lowercase hex characters of the expected digest.
        digest_prefix: String,
    },
    /// Decompressed blob exceeded the configured maximum byte limit.
    #[error("decompress blob: payload for {digest_prefix} exceeds limit of {max_bytes} bytes")]
    BlobTooLarge {
        /// First 8 lowercase hex characters of the expected digest.
        digest_prefix: String,
        /// Configured decompression ceiling in bytes.
        max_bytes: u64,
    },
    /// Gzip compression failed.
    #[error("compress blob: {context}")]
    Compression {
        /// Redacted compression failure context.
        context: String,
    },
    /// Gzip decompression failed.
    #[error("decompress blob: {context}")]
    Decompression {
        /// Redacted decompression failure context.
        context: String,
    },
    /// Manifest contents failed structural or semantic validation.
    #[error("parse snapshot manifest: {context}")]
    ManifestFormat {
        /// Redacted manifest validation failure context.
        context: String,
    },
    /// Manifest carried an unsupported `format_version`.
    #[error("parse snapshot manifest: unsupported format_version {version}")]
    UnsupportedManifestVersion {
        /// Encountered format version integer.
        version: u32,
    },
    /// Garbage collection aborted because one or more manifests could not be read or parsed.
    #[error("garbage collect store: aborted because {count} manifest(s) are unreadable or corrupt")]
    CorruptManifests {
        /// Count of unreadable or corrupt manifest entries encountered.
        count: usize,
    },
    /// JSON serialization or deserialization failed without echoing raw input.
    #[error("json codec: {context}")]
    Json {
        /// Redacted JSON failure context.
        context: String,
    },
    /// TOML serialization or deserialization failed without echoing raw input.
    #[error("toml codec: {context}")]
    Toml {
        /// Redacted TOML failure context.
        context: String,
    },
    /// Unix timestamp fell outside the supported `1970..=9999` UTC formatting range.
    #[error("format timestamp: unix timestamp {unix_seconds} is out of supported range")]
    TimestampOutOfRange {
        /// Out-of-range Unix timestamp in seconds.
        unix_seconds: i64,
    },
    /// Pagination cursor was not a valid snapshot identifier.
    #[error("list manifests: invalid pagination cursor")]
    InvalidCursor,
    /// Requested snapshot manifest did not exist in the store.
    #[error("load snapshot: snapshot not found")]
    SnapshotNotFound,
    /// No `pre-restore` safety snapshot was available for undo.
    #[error("undo restore: no pre-restore safety snapshot found")]
    NoPreRestoreSnapshot,
    /// A regular file entry lacked a content digest required for verification or restore.
    #[error("restore target: regular file entry is missing content digest")]
    MissingBlobDigest,
    /// A target batch write failed, and all previously modified files were rolled back cleanly.
    #[error("apply restore: write failed and touched files were rolled back: {context}")]
    ApplyFailedRolledBack {
        /// Redacted write failure context.
        context: String,
    },
    /// A target batch write failed and rollback also encountered an error.
    #[error(
        "apply restore: write failed ({write_context}) and rollback failed ({rollback_context})"
    )]
    RollbackFailed {
        /// Redacted write failure context.
        write_context: String,
        /// Redacted rollback failure context.
        rollback_context: String,
    },
    /// Exclusive store lock was already held.
    #[error("lock store: exclusive store lock is already held")]
    StoreLocked,
    /// Store or input state violated an invariant.
    #[error("store operation: {context}")]
    InvalidState {
        /// Redacted invariant failure context.
        context: String,
    },
    /// Encrypted or framed bundle violated structural invariants.
    #[error("parse bundle: {context}")]
    BundleFormat {
        /// Redacted bundle format failure context.
        context: String,
    },
    /// Bundle carried an unsupported `format_version`.
    #[error("parse bundle: unsupported format_version {version}")]
    UnsupportedBundleVersion {
        /// Encountered bundle format version integer.
        version: u32,
    },
    /// Bundle plaintext or ciphertext exceeded the configured size cap.
    #[error("bundle codec: payload exceeds limit of {max_bytes} bytes")]
    BundleTooLarge {
        /// Configured bundle size ceiling in bytes.
        max_bytes: u64,
    },
    /// Framed bundle header exceeded the hard header length cap.
    #[error("parse bundle: header exceeds limit of {max_bytes} bytes")]
    BundleHeaderTooLarge {
        /// Configured header length ceiling in bytes.
        max_bytes: usize,
    },
    /// Bundle payload bytes did not match the declared SHA-256 digest or byte length.
    #[error("verify bundle: {context}")]
    BundleIntegrityMismatch {
        /// Redacted integrity failure context.
        context: String,
    },
}

#[cfg(test)]
mod tests {
    use bak_core::{ConfigError, DigestError, PathError, RestoreError, SnapshotIdError};

    use super::*;

    #[test]
    fn errors_should_start_lowercase() {
        let samples = vec![
            CasError::Core(CoreError::Path(PathError::Empty)),
            CasError::Core(CoreError::Digest(DigestError::InvalidHex)),
            CasError::Core(CoreError::SnapshotId(SnapshotIdError::InvalidFormat)),
            CasError::Core(CoreError::Config(ConfigError::InvalidIgnorePattern)),
            CasError::Core(CoreError::Restore(RestoreError::DriftConflict)),
            CasError::Fs(FsError::NotFound),
            CasError::IntegrityMismatch {
                digest_prefix: "01234567".to_owned(),
            },
            CasError::BlobTooLarge {
                digest_prefix: "01234567".to_owned(),
                max_bytes: 1024,
            },
            CasError::Compression {
                context: "encoder failed".to_owned(),
            },
            CasError::Decompression {
                context: "invalid gzip stream".to_owned(),
            },
            CasError::ManifestFormat {
                context: "invalid entry".to_owned(),
            },
            CasError::UnsupportedManifestVersion { version: 99 },
            CasError::CorruptManifests { count: 2 },
            CasError::Json {
                context: "syntax error".to_owned(),
            },
            CasError::Toml {
                context: "syntax error".to_owned(),
            },
            CasError::TimestampOutOfRange { unix_seconds: -1 },
            CasError::InvalidCursor,
            CasError::SnapshotNotFound,
            CasError::NoPreRestoreSnapshot,
            CasError::MissingBlobDigest,
            CasError::ApplyFailedRolledBack {
                context: "disk full".to_owned(),
            },
            CasError::RollbackFailed {
                write_context: "disk full".to_owned(),
                rollback_context: "permission denied".to_owned(),
            },
            CasError::StoreLocked,
            CasError::InvalidState {
                context: "duplicate entry".to_owned(),
            },
            CasError::Cipher(CipherError::InvalidRecipient),
            CasError::BundleFormat {
                context: "bad magic".to_owned(),
            },
            CasError::UnsupportedBundleVersion { version: 9 },
            CasError::BundleTooLarge { max_bytes: 1024 },
            CasError::BundleHeaderTooLarge { max_bytes: 1024 },
            CasError::BundleIntegrityMismatch {
                context: "sha256 mismatch".to_owned(),
            },
        ];

        for err in samples {
            let msg = err.to_string();
            assert!(
                matches!(msg.chars().next(), Some(c) if c.is_ascii_lowercase()),
                "error message must start lowercase: {msg}"
            );
        }
    }
}
