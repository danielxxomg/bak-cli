//! Typed domain error definitions for `bak-core`.
//!
//! All error messages start lowercase, include operation context, and never
//! embed secrets, tokens, raw usernames, or absolute home paths.

use thiserror::Error;

/// Errors raised when validating or normalizing a relative path or root string.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PathError {
    /// Input path was empty.
    #[error("validate relative path: path is empty")]
    Empty,
    /// Input path contained a NUL or control character.
    #[error("validate relative path: control character is forbidden")]
    ControlChar,
    /// Input path started or ended with a path separator.
    #[error("validate relative path: leading or trailing separator is forbidden")]
    LeadingOrTrailingSeparator,
    /// Input path contained an empty segment (`//`).
    #[error("validate relative path: empty path segment is forbidden")]
    EmptySegment,
    /// Input path contained a `.` or `..` traversal segment.
    #[error("validate relative path: dot or parent traversal segment is forbidden")]
    TraversalSegment,
    /// Input path contained a Windows drive prefix such as `C:`.
    #[error("validate relative path: drive prefix is forbidden")]
    DrivePrefix,
    /// Input path used a UNC prefix such as `\\server\share`.
    #[error("validate relative path: unc prefix is forbidden")]
    UncPrefix,
    /// Input path contained a Windows reserved device name.
    #[error("validate relative path: reserved device name is forbidden")]
    ReservedDeviceName,
    /// Verified root string was empty or contained a NUL byte.
    #[error("validate root path: root string is invalid")]
    InvalidRoot,
}

/// Errors raised when validating a [`crate::ProfileSlug`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SlugError {
    /// Slug was empty or exceeded 32 bytes.
    #[error("validate profile slug: length must be between 1 and 32")]
    InvalidLength,
    /// Slug did not start with an ASCII lowercase letter or digit.
    #[error("validate profile slug: must start with lowercase ascii letter or digit")]
    InvalidStart,
    /// Slug contained disallowed characters outside `[a-z0-9_-]`.
    #[error("validate profile slug: contains invalid ascii character")]
    InvalidChar,
}

/// Errors raised when parsing or constructing a [`crate::SnapshotId`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SnapshotIdError {
    /// Snapshot ID did not match `snap_<YYYYMMDDTHHMMSSZ>_<hash8>`.
    #[error("parse snapshot id: invalid format")]
    InvalidFormat,
    /// Timestamp portion did not represent a valid UTC calendar date/time.
    #[error("parse snapshot id: invalid utc timestamp")]
    InvalidTimestamp,
    /// Hash suffix was not 8 lowercase hexadecimal characters.
    #[error("parse snapshot id: hash suffix must be 8 lowercase hex characters")]
    InvalidHashSuffix,
}

/// Errors raised when parsing a hex-encoded [`crate::BlobDigest`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DigestError {
    /// Hex digest did not match the algorithm's expected character count.
    #[error("parse blob digest: expected {expected} lowercase hex characters, got {actual}")]
    InvalidLength {
        /// Expected hex string length.
        expected: usize,
        /// Actual hex string length.
        actual: usize,
    },
    /// Hex digest contained non-lowercase-hex bytes.
    #[error("parse blob digest: contains non-hex or uppercase character")]
    InvalidHex,
}

/// Errors raised when validating [`crate::AppConfig`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ConfigError {
    /// Standard debounce interval was zero or exceeded the safe maximum.
    #[error("validate config: debounce_seconds must be between 1 and {max}")]
    InvalidDebounce {
        /// Upper bound in seconds.
        max: u64,
    },
    /// Volatile debounce interval was zero or exceeded the safe maximum.
    #[error("validate config: volatile_debounce_seconds must be between 1 and {max}")]
    InvalidVolatileDebounce {
        /// Upper bound in seconds.
        max: u64,
    },
    /// `include_credentials_enabled_at` held a negative Unix timestamp.
    #[error("validate config: include_credentials_enabled_at must be non-negative")]
    InvalidCredentialTimestamp,
    /// An entry in `extra_paths` failed canonical relative path validation.
    #[error("validate config: invalid extra_paths entry: {0}")]
    InvalidExtraPath(#[source] PathError),
    /// An entry in `ignore_patterns` was empty or contained control characters.
    #[error("validate config: ignore pattern is empty or contains control characters")]
    InvalidIgnorePattern,
}

/// Errors raised while constructing, confirming, or applying a restore plan.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RestoreError {
    /// Restore plan contained no target entries.
    #[error("plan restore: target list is empty")]
    EmptyPlan,
    /// Restore plan attempted to target a Tier-0 always-excluded path.
    #[error("plan restore: target path is always excluded by policy")]
    ExcludedTarget,
    /// Restore plan contained colliding case-folded paths.
    #[error("plan restore: duplicate case-folded target path")]
    DuplicateTarget,
    /// Confirmation token did not match `ctok_<hash16>`.
    #[error("confirm restore: token format is invalid")]
    InvalidTokenFormat,
    /// Confirmation token had expired at confirmation time.
    #[error("confirm restore: confirmation token has expired")]
    TokenExpired,
    /// Provided confirmation token did not match the previewed token.
    #[error("confirm restore: confirmation token mismatch")]
    TokenMismatch,
    /// Live target files changed between preview and confirmation.
    #[error("confirm restore: live files drifted since preview")]
    DriftConflict,
    /// Pre-restore safety snapshot did not cover every restore target.
    #[error("confirm restore: safety snapshot missing {missing} target(s)")]
    IncompleteSafetySnapshot {
        /// Count of targets absent from the safety snapshot.
        missing: usize,
    },
}

/// Errors raised while building or finalizing an export plan.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ExportError {
    /// Credential export lacked both explicit `--include-credentials` and `--confirm-credentials`.
    #[error("export credentials: both explicit include and confirm flags are required")]
    CredentialsNotConfirmed,
    /// Plain-directory export was requested after scanning detected secrets.
    #[error("export plain dir: secret scanner reported {hit_count} hit(s)")]
    SecretsDetected {
        /// Number of secret hits reported by the scanner.
        hit_count: usize,
    },
}

/// Errors raised while verifying an untrusted import bundle.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ImportError {
    /// Bundle exceeded the configured maximum entry count.
    #[error("verify import: entry count {actual} exceeds limit {limit}")]
    TooManyEntries {
        /// Observed entry count.
        actual: usize,
        /// Configured cap.
        limit: usize,
    },
    /// A single entry exceeded the per-file size limit.
    #[error("verify import: file size {actual} exceeds limit {limit}")]
    FileSizeExceeded {
        /// Entry byte length.
        actual: u64,
        /// Configured per-file cap.
        limit: u64,
    },
    /// Combined bundle size exceeded the total size limit or overflowed `u64`.
    #[error("verify import: total bundle size exceeds limit {limit}")]
    TotalSizeExceeded {
        /// Configured total byte cap.
        limit: u64,
    },
    /// An entry path failed canonical relative path validation.
    #[error("verify import: invalid entry path: {0}")]
    InvalidPath(#[source] PathError),
    /// Two entries collided under case-folded comparison.
    #[error("verify import: duplicate case-folded entry path")]
    DuplicatePath,
    /// A symlink target was absolute or escaped the verified root.
    #[error("verify import: symlink target escapes verified root")]
    EscapingSymlink,
    /// Bundle contained a Tier-0 always-excluded path.
    #[error("verify import: entry is always excluded by policy")]
    AlwaysExcludedEntry,
    /// Bundle contained credential entries while opt-in was disabled.
    #[error("verify import: credential entries require explicit opt-in")]
    CredentialsRequireOptIn,
}

/// Errors returned by [`crate::SafeFs`] implementations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FsError {
    /// Requested entry did not exist.
    #[error("filesystem operation: entry not found")]
    NotFound,
    /// Requested operation lacked OS permissions.
    #[error("filesystem operation: permission denied")]
    PermissionDenied,
    /// Path traversal encountered a symlink or reparse point.
    #[error("filesystem operation: symlink or reparse point refused")]
    SymlinkRefused,
    /// Exclusive lock was already held by another process.
    #[error("filesystem operation: lock is already held")]
    WouldBlock,
    /// Operation is unsupported on the current platform.
    #[error("filesystem operation: unsupported on this platform")]
    Unsupported,
    /// Underlying OS error without leaking raw paths or usernames.
    #[error("filesystem operation failed: {context}")]
    Io {
        /// Redacted operation context.
        context: String,
    },
}

/// Errors returned by [`crate::Scheduler`] implementations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SchedulerError {
    /// Executable path was empty or invalid.
    #[error("scheduler operation: executable path is invalid")]
    InvalidExecutablePath,
    /// Platform scheduler command failed or was unavailable.
    #[error("scheduler operation failed: {context}")]
    Backend {
        /// Redacted backend failure context.
        context: String,
    },
    /// Scheduling is unsupported in this environment.
    #[error("scheduler operation: unsupported on this platform")]
    Unsupported,
}

/// Errors returned by [`crate::BundleCipher`] implementations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CipherError {
    /// Recipient string was malformed.
    #[error("cipher operation: invalid recipient format")]
    InvalidRecipient,
    /// Identity or passphrase failed authentication or decryption.
    #[error("cipher operation: authentication or decryption failed")]
    AuthenticationFailed,
    /// Encryption or decryption I/O failure.
    #[error("cipher operation failed: {context}")]
    Io {
        /// Redacted cipher failure context.
        context: String,
    },
}

/// Unified top-level domain error wrapping all `bak-core` error enums.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CoreError {
    /// Path validation failure.
    #[error(transparent)]
    Path(#[from] PathError),
    /// Profile slug validation failure.
    #[error(transparent)]
    Slug(#[from] SlugError),
    /// Snapshot ID parsing failure.
    #[error(transparent)]
    SnapshotId(#[from] SnapshotIdError),
    /// Blob digest parsing failure.
    #[error(transparent)]
    Digest(#[from] DigestError),
    /// Configuration validation failure.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// Restore state-machine failure.
    #[error(transparent)]
    Restore(#[from] RestoreError),
    /// Export state-machine failure.
    #[error(transparent)]
    Export(#[from] ExportError),
    /// Import verification failure.
    #[error(transparent)]
    Import(#[from] ImportError),
    /// Safe filesystem port failure.
    #[error(transparent)]
    Fs(#[from] FsError),
    /// Scheduler port failure.
    #[error(transparent)]
    Scheduler(#[from] SchedulerError),
    /// Bundle cipher port failure.
    #[error(transparent)]
    Cipher(#[from] CipherError),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_should_start_lowercase() {
        let samples: Vec<CoreError> = vec![
            PathError::Empty.into(),
            SlugError::InvalidLength.into(),
            SnapshotIdError::InvalidFormat.into(),
            DigestError::InvalidHex.into(),
            ConfigError::InvalidDebounce { max: 86_400 }.into(),
            RestoreError::DriftConflict.into(),
            ExportError::CredentialsNotConfirmed.into(),
            ImportError::EscapingSymlink.into(),
            FsError::WouldBlock.into(),
            SchedulerError::Unsupported.into(),
            CipherError::AuthenticationFailed.into(),
        ];

        for err in samples {
            let msg = err.to_string();
            let first = msg.chars().next();
            assert!(
                matches!(first, Some(c) if c.is_ascii_lowercase()),
                "error message must start lowercase: {msg}"
            );
        }
    }
}
