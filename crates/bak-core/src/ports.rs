//! The three real port seams owned by `bak-core`.
//!
//! Only [`SafeFs`], [`Scheduler`], and [`BundleCipher`] are abstracted here;
//! storage, scanning, clocking, logging, and config loading remain concrete.

use std::fmt;
use std::io::{Read, Write};

use crate::error::{CipherError, FsError, SchedulerError};
use crate::types::{CanonicalRelPath, EntryMeta, ProfileSlug, SecretBytes, VerifiedRoot};

/// Directory entry metadata returned by [`SafeFs::list_dir`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    /// Entry basename inside the listed directory.
    pub name: String,
    /// `true` when the entry is a directory.
    pub is_dir: bool,
    /// `true` when the entry is a symbolic link (never dereferenced).
    pub is_symlink: bool,
    /// Entry byte size.
    pub size: u64,
    /// POSIX permission bits (or synthesized equivalent on Windows).
    pub mode: u32,
    /// Modification time in Unix seconds.
    pub mtime_unix: i64,
}

/// RAII exclusive lock handle returned by [`SafeFs::try_lock_exclusive`].
///
/// Dropping this value releases the underlying OS lock without exposing OS types
/// in `bak-core`.
pub struct LockGuard {
    release: Option<Box<dyn FnOnce() + Send>>,
}

impl LockGuard {
    /// Creates a new lock guard whose `release` closure runs once on drop.
    #[must_use]
    pub fn new(release: impl FnOnce() + Send + 'static) -> Self {
        Self {
            release: Some(Box::new(release)),
        }
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            release();
        }
    }
}

impl fmt::Debug for LockGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LockGuard(..)")
    }
}

/// Typed scheduling cadence passed to [`Scheduler::install`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScheduleInterval {
    /// Run every `N` minutes.
    Minutes(u16),
    /// Run once per hour.
    Hourly,
    /// Run once daily at the specified local hour and minute.
    Daily {
        /// Hour in `0..=23`.
        hour: u8,
        /// Minute in `0..=59`.
        minute: u8,
    },
}

/// Current installation state reported by [`Scheduler::status`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleStatus {
    /// A managed scheduler entry is installed.
    Installed {
        /// Whether the entry is currently enabled.
        enabled: bool,
        /// Configured cadence when known.
        interval: Option<ScheduleInterval>,
    },
    /// No managed scheduler entry exists for the slug.
    NotInstalled,
    /// Scheduler status could not be determined.
    Unknown,
}

/// Encryption parameters passed to [`BundleCipher::encrypt_writer`].
pub enum EncryptionSpec {
    /// Encrypt to an `age` public recipient string.
    Recipient(String),
    /// Encrypt with a zeroized passphrase buffer.
    Passphrase(SecretBytes),
}

impl fmt::Debug for EncryptionSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Recipient(recipient) => f.debug_tuple("Recipient").field(recipient).finish(),
            Self::Passphrase(secret) => f.debug_tuple("Passphrase").field(secret).finish(),
        }
    }
}

/// Decryption parameters passed to [`BundleCipher::decrypt_reader`].
pub enum DecryptionSpec {
    /// Decrypt with a zeroized `age` private identity payload.
    Identity(SecretBytes),
    /// Decrypt with a zeroized passphrase buffer.
    Passphrase(SecretBytes),
}

impl fmt::Debug for DecryptionSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Identity(secret) => f.debug_tuple("Identity").field(secret).finish(),
            Self::Passphrase(secret) => f.debug_tuple("Passphrase").field(secret).finish(),
        }
    }
}

/// Root-scoped, symlink-safe filesystem abstraction implemented by `bak-os::OsFs`.
pub trait SafeFs {
    /// Reads a regular file without dereferencing symlinks.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] on missing entries, permission errors, symlink refusals, or I/O failures.
    fn read_file(&self, root: &VerifiedRoot, rel: &CanonicalRelPath) -> Result<Vec<u8>, FsError>;

    /// Atomically replaces `rel` after creating a private temp file with `mode` before writing.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if creating, syncing, or atomically replacing the file fails.
    fn write_atomic(
        &self,
        root: &VerifiedRoot,
        rel: &CanonicalRelPath,
        data: &[u8],
        mode: u32,
    ) -> Result<(), FsError>;

    /// Writes `data` atomically without forcing per-file `fsync`, for batched commits
    /// followed by [`SafeFs::sync_root`].
    ///
    /// Defaults to [`SafeFs::write_atomic`].
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if creating or atomically replacing the file fails.
    fn write_atomic_deferred(
        &self,
        root: &VerifiedRoot,
        rel: &CanonicalRelPath,
        data: &[u8],
        mode: u32,
    ) -> Result<(), FsError> {
        self.write_atomic(root, rel, data, mode)
    }

    /// Flushes prior [`SafeFs::write_atomic_deferred`] writes under `root` before
    /// committing a durable manifest.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if opening or syncing the root fails.
    fn sync_root(&self, _root: &VerifiedRoot) -> Result<(), FsError> {
        Ok(())
    }

    /// Reads a symbolic link target without dereferencing it.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if `rel` is missing or not a symlink.
    fn read_link(&self, root: &VerifiedRoot, rel: &CanonicalRelPath) -> Result<String, FsError>;

    /// Lists direct children of `rel`, or of `root` itself when `rel` is `None`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if the directory cannot be opened safely or enumerated.
    fn list_dir(
        &self,
        root: &VerifiedRoot,
        rel: Option<&CanonicalRelPath>,
    ) -> Result<Vec<DirEntry>, FsError>;

    /// Removes a file or symlink without traversing parent symlinks.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if the entry cannot be removed safely.
    fn remove_file(&self, root: &VerifiedRoot, rel: &CanonicalRelPath) -> Result<(), FsError>;

    /// Reads metadata for `rel` without dereferencing the final symlink.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if `rel` cannot be inspected safely.
    fn metadata(&self, root: &VerifiedRoot, rel: &CanonicalRelPath) -> Result<EntryMeta, FsError>;

    /// Creates `rel` (or `root` when `None`) with private owner-only permissions (`0700` / user DACL).
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if creating the directory or enforcing private permissions fails.
    fn ensure_private_dir(
        &self,
        root: &VerifiedRoot,
        rel: Option<&CanonicalRelPath>,
    ) -> Result<(), FsError>;

    /// Acquires a non-blocking exclusive lock on `rel`, returning an RAII [`LockGuard`].
    ///
    /// # Errors
    ///
    /// Returns [`FsError::WouldBlock`] if already locked, or another [`FsError`] on failure.
    fn try_lock_exclusive(
        &self,
        root: &VerifiedRoot,
        rel: &CanonicalRelPath,
    ) -> Result<LockGuard, FsError>;

    /// Creates a relative symbolic link at `rel` pointing to `target`.
    ///
    /// Implementations on platforms without unprivileged symlinks may return [`FsError::Unsupported`].
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if symlink creation is unsupported or fails.
    fn create_symlink_relative(
        &self,
        root: &VerifiedRoot,
        rel: &CanonicalRelPath,
        target: &str,
    ) -> Result<(), FsError>;
}

/// Platform background scheduler port (`systemd --user`, `launchd`, Task Scheduler).
pub trait Scheduler {
    /// Installs or updates a managed scheduled task for `slug`.
    ///
    /// # Errors
    ///
    /// Returns [`SchedulerError`] if installation fails or is unsupported.
    fn install(
        &self,
        slug: &ProfileSlug,
        interval: ScheduleInterval,
        exe_path: &str,
    ) -> Result<(), SchedulerError>;

    /// Removes the managed scheduled task identified by `slug`.
    ///
    /// # Errors
    ///
    /// Returns [`SchedulerError`] if removal fails or is unsupported.
    fn remove(&self, slug: &ProfileSlug) -> Result<(), SchedulerError>;

    /// Queries the status of the managed scheduled task identified by `slug`.
    ///
    /// # Errors
    ///
    /// Returns [`SchedulerError`] if status inspection fails.
    fn status(&self, slug: &ProfileSlug) -> Result<ScheduleStatus, SchedulerError>;
}

/// Streaming bundle encryption/decryption port implemented by `bak-cas` via `age`.
pub trait BundleCipher {
    /// Wraps `out` in a streaming encrypting writer.
    ///
    /// # Errors
    ///
    /// Returns [`CipherError`] if `spec` is invalid or stream initialization fails.
    fn encrypt_writer<'a>(
        &self,
        out: &'a mut dyn Write,
        spec: &EncryptionSpec,
    ) -> Result<Box<dyn Write + 'a>, CipherError>;

    /// Wraps `input` in a streaming decrypting reader.
    ///
    /// # Errors
    ///
    /// Returns [`CipherError`] if `spec` fails validation or header authentication fails.
    fn decrypt_reader<'a>(
        &self,
        input: &'a mut dyn Read,
        spec: &DecryptionSpec,
    ) -> Result<Box<dyn Read + 'a>, CipherError>;
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    #[test]
    fn lock_guard_should_run_release_on_drop() {
        let released = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&released);
        {
            let guard = LockGuard::new(move || flag.store(true, Ordering::SeqCst));
            assert_eq!(format!("{guard:?}"), "LockGuard(..)");
            assert!(!released.load(Ordering::SeqCst));
        }
        assert!(released.load(Ordering::SeqCst));
    }

    #[test]
    fn cipher_specs_should_redact_passphrase_and_identity() {
        let enc = EncryptionSpec::Passphrase(SecretBytes::new(b"pw".to_vec()));
        let enc_rec = EncryptionSpec::Recipient("age1pq1test".to_owned());
        let dec = DecryptionSpec::Identity(SecretBytes::new(b"AGE-SECRET-KEY-1".to_vec()));
        let dec_pw = DecryptionSpec::Passphrase(SecretBytes::new(b"pw".to_vec()));
        assert_eq!(format!("{enc:?}"), "Passphrase([REDACTED])");
        assert_eq!(format!("{enc_rec:?}"), "Recipient(\"age1pq1test\")");
        assert_eq!(format!("{dec:?}"), "Identity([REDACTED])");
        assert_eq!(format!("{dec_pw:?}"), "Passphrase([REDACTED])");
    }
}
