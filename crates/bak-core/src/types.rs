//! Core domain newtypes, metadata structs, and secret wrappers.

use std::borrow::Cow;
use std::fmt;

use zeroize::Zeroizing;

use crate::error::{DigestError, PathError, RestoreError, SlugError, SnapshotIdError};

const SNAPSHOT_ID_PREFIX: &str = "snap_";
const RESTORE_TOKEN_PREFIX: &str = "ctok_";
const REDACTED_MARKER: &str = "[REDACTED]";
const HEX_CHARS: &[u8; 16] = b"0123456789abcdef";

/// Returns the canonical placeholder used whenever a secret value must be masked.
#[must_use]
pub const fn mask_secret() -> &'static str {
    REDACTED_MARKER
}

/// Canonical relative path beneath a [`VerifiedRoot`].
///
/// Enforced invariants:
/// - normalized to `/` separators (`\` becomes `/`)
/// - non-empty, no leading or trailing `/`, no empty segments
/// - no `.` or `..` segments
/// - no Windows drive prefixes (`C:`), UNC prefixes (`\\server\`), control chars, or NUL
/// - no Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1..9`, `LPT1..9`),
///   including with extensions such as `nul.json`
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CanonicalRelPath(String);

impl CanonicalRelPath {
    /// Parses and normalizes a relative path string.
    ///
    /// # Errors
    ///
    /// Returns [`PathError`] if the input violates any containment or portability invariant.
    pub fn parse(raw: &str) -> Result<Self, PathError> {
        if raw.is_empty() {
            return Err(PathError::Empty);
        }
        if raw.chars().any(char::is_control) {
            return Err(PathError::ControlChar);
        }
        if raw.starts_with(r"\\") || raw.starts_with("//") {
            return Err(PathError::UncPrefix);
        }

        let normalized = raw.replace('\\', "/");
        if normalized.starts_with('/') || normalized.ends_with('/') {
            return Err(PathError::LeadingOrTrailingSeparator);
        }

        for (idx, segment) in normalized.split('/').enumerate() {
            if segment.is_empty() {
                return Err(PathError::EmptySegment);
            }
            if segment == "." || segment == ".." {
                return Err(PathError::TraversalSegment);
            }
            if idx == 0 && has_drive_prefix(segment) {
                return Err(PathError::DrivePrefix);
            }
            if is_windows_reserved_name(segment) {
                return Err(PathError::ReservedDeviceName);
            }
        }

        Ok(Self(normalized))
    }

    /// Returns the normalized `/`-separated path string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Derives the lowercased comparison key used for containment and dedup checks.
    #[must_use]
    pub fn case_fold_key(&self) -> CaseFoldKey {
        CaseFoldKey(self.0.to_lowercase())
    }

    /// Returns the final path segment (file name).
    #[must_use]
    pub fn file_name(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or(self.0.as_str())
    }

    /// Returns the parent directory path, if any.
    #[must_use]
    pub fn parent(&self) -> Option<&str> {
        self.0.rsplit_once('/').map(|(parent, _)| parent)
    }

    /// Returns the file extension without the leading dot, if present.
    #[must_use]
    pub fn extension(&self) -> Option<&str> {
        let name = self.file_name();
        let (stem, ext) = name.rsplit_once('.')?;
        if stem.is_empty() || ext.is_empty() {
            return None;
        }
        Some(ext)
    }
}

impl fmt::Display for CanonicalRelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for CanonicalRelPath {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Lowercased comparison key derived from [`CanonicalRelPath`].
///
/// Use this type for all containment sets, deduplication maps, and collision detection
/// so behavior stays consistent across case-sensitive and case-insensitive filesystems.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CaseFoldKey(String);

impl CaseFoldKey {
    /// Creates a case-folded key from a validated [`CanonicalRelPath`].
    #[must_use]
    pub fn from_rel_path(path: &CanonicalRelPath) -> Self {
        path.case_fold_key()
    }

    /// Returns the lowercased normalized path string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the lowercased final path segment (file name).
    #[must_use]
    pub fn file_name(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or(self.0.as_str())
    }
}

impl fmt::Display for CaseFoldKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for CaseFoldKey {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Strictly validated ASCII slug (`^[a-z0-9][a-z0-9_-]{0,31}$`).
///
/// Safe for scheduler identifiers, unit names, and CLI flags with zero shell injection risk.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProfileSlug(String);

impl ProfileSlug {
    /// Validates and constructs a profile slug.
    ///
    /// # Errors
    ///
    /// Returns [`SlugError`] if the slug violates length or ASCII character rules.
    pub fn parse(raw: &str) -> Result<Self, SlugError> {
        let bytes = raw.as_bytes();
        if bytes.is_empty() || bytes.len() > 32 {
            return Err(SlugError::InvalidLength);
        }
        let first = bytes[0];
        if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
            return Err(SlugError::InvalidStart);
        }
        if !bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
        {
            return Err(SlugError::InvalidChar);
        }
        Ok(Self(raw.to_owned()))
    }

    /// Returns the validated slug string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ProfileSlug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for ProfileSlug {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Sortable, Windows-safe snapshot identifier: `snap_<YYYYMMDDTHHMMSSZ>_<hash8>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SnapshotId(String);

impl SnapshotId {
    /// Constructs a snapshot ID from a UTC timestamp (`YYYYMMDDTHHMMSSZ`) and 8 lowercase hex chars.
    ///
    /// # Errors
    ///
    /// Returns [`SnapshotIdError`] if either component is malformed.
    pub fn new(timestamp_utc: &str, hash8: &str) -> Result<Self, SnapshotIdError> {
        validate_utc_timestamp(timestamp_utc)?;
        validate_lowercase_hex(hash8, 8).map_err(|()| SnapshotIdError::InvalidHashSuffix)?;
        Ok(Self(format!("{SNAPSHOT_ID_PREFIX}{timestamp_utc}_{hash8}")))
    }

    /// Parses and validates an existing snapshot ID string.
    ///
    /// # Errors
    ///
    /// Returns [`SnapshotIdError`] if the string does not match the canonical format.
    pub fn parse(raw: &str) -> Result<Self, SnapshotIdError> {
        let rest = raw
            .strip_prefix(SNAPSHOT_ID_PREFIX)
            .ok_or(SnapshotIdError::InvalidFormat)?;
        let (ts, hash) = rest.split_once('_').ok_or(SnapshotIdError::InvalidFormat)?;
        Self::new(ts, hash)
    }

    /// Returns the full snapshot ID string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the `YYYYMMDDTHHMMSSZ` timestamp component.
    #[must_use]
    pub fn timestamp_utc(&self) -> &str {
        &self.0[SNAPSHOT_ID_PREFIX.len()..SNAPSHOT_ID_PREFIX.len() + 16]
    }

    /// Returns the 8-character lowercase hex disambiguator suffix.
    #[must_use]
    pub fn hash_suffix(&self) -> &str {
        &self.0[SNAPSHOT_ID_PREFIX.len() + 17..]
    }
}

impl fmt::Display for SnapshotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for SnapshotId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Content hash algorithm tag for forward agility.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HashAlgorithm {
    /// SHA-256 256-bit digest.
    Sha256,
}

impl HashAlgorithm {
    /// Returns the byte length of digests produced by this algorithm.
    #[must_use]
    pub const fn byte_len(self) -> usize {
        match self {
            Self::Sha256 => 32,
        }
    }
}

/// Tagged 32-byte content digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlobDigest {
    alg: HashAlgorithm,
    bytes: [u8; 32],
}

impl BlobDigest {
    /// Creates a SHA-256 digest from raw bytes.
    #[must_use]
    pub const fn sha256(bytes: [u8; 32]) -> Self {
        Self {
            alg: HashAlgorithm::Sha256,
            bytes,
        }
    }

    /// Parses a lowercase hex digest for the specified algorithm.
    ///
    /// # Errors
    ///
    /// Returns [`DigestError`] if the hex string has the wrong length or non-lowercase hex bytes.
    pub fn parse_hex(alg: HashAlgorithm, hex: &str) -> Result<Self, DigestError> {
        let expected = alg.byte_len() * 2;
        if hex.len() != expected {
            return Err(DigestError::InvalidLength {
                expected,
                actual: hex.len(),
            });
        }
        let raw = hex.as_bytes();
        let (pairs, _) = raw.as_chunks::<2>();
        let mut bytes = [0u8; 32];
        for (dst, &[hi_b, lo_b]) in bytes.iter_mut().zip(pairs) {
            let hi = decode_lower_hex_nibble(hi_b).ok_or(DigestError::InvalidHex)?;
            let lo = decode_lower_hex_nibble(lo_b).ok_or(DigestError::InvalidHex)?;
            *dst = (hi << 4) | lo;
        }
        Ok(Self { alg, bytes })
    }

    /// Returns the algorithm tag.
    #[must_use]
    pub const fn alg(&self) -> HashAlgorithm {
        self.alg
    }

    /// Returns the raw digest bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.bytes
    }

    /// Encodes the digest as lowercase hexadecimal.
    #[must_use]
    pub fn to_hex(&self) -> String {
        encode_hex(&self.bytes)
    }

    /// Returns the first 8 lowercase hex characters (suitable for [`SnapshotId`]).
    #[must_use]
    pub fn short_hex8(&self) -> String {
        encode_hex(&self.bytes[..4])
    }

    /// Returns the first 16 lowercase hex characters (suitable for [`RestoreToken`]).
    #[must_use]
    pub fn short_hex16(&self) -> String {
        encode_hex(&self.bytes[..8])
    }
}

impl fmt::Display for BlobDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// Short-lived restore confirmation token (`ctok_<hash16>`) bound to a live fingerprint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreToken {
    value: String,
    expires_at_unix: i64,
    live_fingerprint: BlobDigest,
}

impl RestoreToken {
    /// Creates a restore token from a 16-character lowercase hex suffix.
    ///
    /// # Errors
    ///
    /// Returns [`RestoreError::InvalidTokenFormat`] if `hash16` is not 16 lowercase hex chars.
    pub fn new(
        hash16: &str,
        expires_at_unix: i64,
        live_fingerprint: BlobDigest,
    ) -> Result<Self, RestoreError> {
        validate_lowercase_hex(hash16, 16).map_err(|()| RestoreError::InvalidTokenFormat)?;
        Ok(Self {
            value: format!("{RESTORE_TOKEN_PREFIX}{hash16}"),
            expires_at_unix,
            live_fingerprint,
        })
    }

    /// Derives a restore token directly from a digest prefix.
    #[must_use]
    pub fn from_digest(
        token_digest: &BlobDigest,
        expires_at_unix: i64,
        live_fingerprint: BlobDigest,
    ) -> Self {
        Self {
            value: format!("{RESTORE_TOKEN_PREFIX}{}", token_digest.short_hex16()),
            expires_at_unix,
            live_fingerprint,
        }
    }

    /// Returns the serialized `ctok_<hash16>` value.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.value
    }

    /// Returns the Unix expiration timestamp (inclusive expiry boundary).
    #[must_use]
    pub const fn expires_at_unix(&self) -> i64 {
        self.expires_at_unix
    }

    /// Returns the live state fingerprint captured at preview time.
    #[must_use]
    pub const fn live_fingerprint(&self) -> &BlobDigest {
        &self.live_fingerprint
    }

    /// Returns `true` if `now_unix` is at or past the token expiration timestamp.
    #[must_use]
    pub const fn is_expired(&self, now_unix: i64) -> bool {
        now_unix >= self.expires_at_unix
    }

    /// Compares `provided` against this token in constant time over equal lengths.
    #[must_use]
    pub fn matches(&self, provided: &str) -> bool {
        let expected = self.value.as_bytes();
        let actual = provided.as_bytes();
        if expected.len() != actual.len() {
            return false;
        }
        let mut diff = 0u8;
        for (a, b) in expected.iter().zip(actual.iter()) {
            diff |= a ^ b;
        }
        diff == 0
    }
}

/// Zeroized byte wrapper whose [`fmt::Debug`] output is always `[REDACTED]`.
pub struct SecretBytes(Zeroizing<Vec<u8>>);

impl SecretBytes {
    /// Wraps sensitive bytes in a [`Zeroizing`] allocation.
    #[must_use]
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(Zeroizing::new(bytes))
    }

    /// Borrows the underlying sensitive bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_slice()
    }

    /// Returns `true` if the buffer contains zero bytes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the number of secret bytes stored.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }
}

impl fmt::Debug for SecretBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED_MARKER)
    }
}

/// Opaque newtype representing a root directory verified by `bak-os`.
///
/// Construct via [`VerifiedRoot::from_checked_string`] only after resolving and
/// validating the root boundary outside `bak-core`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct VerifiedRoot(String);

impl VerifiedRoot {
    /// Constructs a [`VerifiedRoot`] from a checked, non-empty root path string.
    ///
    /// Intended for `bak-os` after canonicalization and containment verification.
    ///
    /// # Errors
    ///
    /// Returns [`PathError::InvalidRoot`] if `root` is empty or contains NUL bytes.
    pub fn from_checked_string(root: String) -> Result<Self, PathError> {
        if root.is_empty() || root.contains('\0') {
            return Err(PathError::InvalidRoot);
        }
        Ok(Self(root))
    }

    /// Returns the verified root path string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for VerifiedRoot {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Filesystem entry type preserved in manifests and diffs without dereferencing symlinks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryKind {
    /// Regular file.
    Regular,
    /// Symbolic link storing its raw target string.
    Symlink {
        /// Recorded symlink target.
        target: String,
    },
}

/// Metadata captured for a single tracked file or symlink entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryMeta {
    /// Size in bytes (target length or file size).
    pub size: u64,
    /// POSIX permission mode bits (or synthesized equivalent on Windows).
    pub mode: u32,
    /// Last modification time as Unix seconds.
    pub mtime_unix: i64,
    /// Entry kind (regular file or symlink).
    pub kind: EntryKind,
    /// Content digest for regular files when computed.
    pub digest: Option<BlobDigest>,
}

/// Exhaustive diff status with no destructive placeholder variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffStatus {
    /// Entry exists only in the target snapshot.
    Added {
        /// Metadata of the added entry.
        after: EntryMeta,
    },
    /// Entry exists only on live disk.
    Removed {
        /// Metadata of the removed entry.
        before: EntryMeta,
    },
    /// Entry content or metadata changed.
    Modified {
        /// Previous entry metadata.
        before: EntryMeta,
        /// Updated entry metadata.
        after: EntryMeta,
    },
    /// Entry switched between regular file and symlink.
    TypeChanged {
        /// Previous entry kind.
        before: EntryKind,
        /// Updated entry kind.
        after: EntryKind,
    },
    /// Entry was omitted by credential policy for display or export.
    SkippedCredential {
        /// Rule name that classified the entry.
        rule: Cow<'static, str>,
    },
    /// Entry is byte-for-byte unchanged.
    Unchanged,
}

/// Three-tier sensitivity classification governing local, export, display, and MCP rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SensitivityClass {
    /// Tier 2: no credential path rule or content scanner rule matched.
    Clean,
    /// Tier 1: matched an agent credential filename or directory rule.
    CredentialFile {
        /// Matched rule identifier.
        rule: Cow<'static, str>,
    },
    /// Tier 1: matched a content-scanner secret pattern at export time.
    DetectedSecret {
        /// Matched rule identifier.
        rule: Cow<'static, str>,
    },
    /// Tier 0: hard-never boundary excluded even when `include_credentials = true`.
    AlwaysExcluded {
        /// Matched hard-exclusion rule identifier.
        rule: Cow<'static, str>,
    },
}

/// Single entry inside a [`SnapshotManifest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestEntry {
    /// Canonical relative path beneath the verified root.
    pub path: CanonicalRelPath,
    /// Captured entry metadata and optional digest.
    pub meta: EntryMeta,
    /// Path/content sensitivity classification.
    pub sensitivity: SensitivityClass,
    /// Whether this entry holds rotating OAuth/session auth state.
    pub rotating_auth: bool,
}

impl ManifestEntry {
    /// Returns the case-folded containment key for this entry's path.
    #[must_use]
    pub fn case_fold_key(&self) -> CaseFoldKey {
        self.path.case_fold_key()
    }
}

/// Reason a snapshot was recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SnapshotReason {
    /// Explicit user-triggered snapshot.
    Manual,
    /// Background scheduler run.
    Scheduled,
    /// Synchronous `bak hook` checkpoint.
    Hook,
    /// Mandatory safety checkpoint captured before restoring live files.
    PreRestore,
    /// Checkpoint captured immediately before exporting a bundle.
    PreExport,
}

/// Pure domain manifest describing a single snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotManifest {
    id: SnapshotId,
    created_at_unix: i64,
    reason: SnapshotReason,
    contains_credentials: bool,
    contains_rotating_auth: bool,
    entries: Vec<ManifestEntry>,
}

impl SnapshotManifest {
    /// Builds a manifest and derives credential/rotating-auth flags from `entries`.
    #[must_use]
    pub fn new(
        id: SnapshotId,
        created_at_unix: i64,
        reason: SnapshotReason,
        entries: Vec<ManifestEntry>,
    ) -> Self {
        let contains_credentials = entries.iter().any(|entry| {
            matches!(
                entry.sensitivity,
                SensitivityClass::CredentialFile { .. } | SensitivityClass::DetectedSecret { .. }
            )
        });
        let contains_rotating_auth = entries.iter().any(|entry| entry.rotating_auth);
        Self {
            id,
            created_at_unix,
            reason,
            contains_credentials,
            contains_rotating_auth,
            entries,
        }
    }

    /// Returns the snapshot identifier.
    #[must_use]
    pub const fn id(&self) -> &SnapshotId {
        &self.id
    }

    /// Returns the creation timestamp in Unix seconds.
    #[must_use]
    pub const fn created_at_unix(&self) -> i64 {
        self.created_at_unix
    }

    /// Returns the snapshot trigger reason.
    #[must_use]
    pub const fn reason(&self) -> SnapshotReason {
        self.reason
    }

    /// Returns `true` if any entry is classified as a credential or detected secret.
    #[must_use]
    pub const fn contains_credentials(&self) -> bool {
        self.contains_credentials
    }

    /// Returns `true` if any entry is marked as rotating auth state.
    #[must_use]
    pub const fn contains_rotating_auth(&self) -> bool {
        self.contains_rotating_auth
    }

    /// Returns all entries recorded in this manifest.
    #[must_use]
    pub fn entries(&self) -> &[ManifestEntry] {
        &self.entries
    }
}

pub(crate) fn has_drive_prefix(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn is_windows_reserved_name(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or(segment);
    let trimmed = stem.trim_end_matches(' ');
    matches!(
        trimmed.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn validate_utc_timestamp(ts: &str) -> Result<(), SnapshotIdError> {
    let b = ts.as_bytes();
    if b.len() != 16 || b[8] != b'T' || b[15] != b'Z' {
        return Err(SnapshotIdError::InvalidFormat);
    }
    let year = parse_digits(&b[0..4]).ok_or(SnapshotIdError::InvalidTimestamp)?;
    let month = parse_digits(&b[4..6]).ok_or(SnapshotIdError::InvalidTimestamp)?;
    let day = parse_digits(&b[6..8]).ok_or(SnapshotIdError::InvalidTimestamp)?;
    let hour = parse_digits(&b[9..11]).ok_or(SnapshotIdError::InvalidTimestamp)?;
    let minute = parse_digits(&b[11..13]).ok_or(SnapshotIdError::InvalidTimestamp)?;
    let second = parse_digits(&b[13..15]).ok_or(SnapshotIdError::InvalidTimestamp)?;

    if year == 0 || !(1..=12).contains(&month) || hour > 23 || minute > 59 || second > 59 {
        return Err(SnapshotIdError::InvalidTimestamp);
    }
    let max_day = days_in_month(year, month);
    if day == 0 || day > max_day {
        return Err(SnapshotIdError::InvalidTimestamp);
    }
    Ok(())
}

fn parse_digits(slice: &[u8]) -> Option<u32> {
    let mut acc = 0u32;
    for &byte in slice {
        if !byte.is_ascii_digit() {
            return None;
        }
        acc = acc * 10 + u32::from(byte - b'0');
    }
    Some(acc)
}

const fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400) => {
            29
        }
        2 => 28,
        _ => 0,
    }
}

fn validate_lowercase_hex(value: &str, expected_len: usize) -> Result<(), ()> {
    if value.len() != expected_len {
        return Err(());
    }
    if value
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(())
    } else {
        Err(())
    }
}

const fn decode_lower_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(char::from(HEX_CHARS[usize::from(byte >> 4)]));
        out.push(char::from(HEX_CHARS[usize::from(byte & 0x0f)]));
    }
    out
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn canonical_rel_path_should_normalize_backslashes() -> Result<(), PathError> {
        let path = CanonicalRelPath::parse(r".config\opencode\opencode.json")?;
        assert_eq!(path.as_str(), ".config/opencode/opencode.json");
        assert_eq!(path.file_name(), "opencode.json");
        assert_eq!(path.parent(), Some(".config/opencode"));
        assert_eq!(path.extension(), Some("json"));
        Ok(())
    }

    #[test]
    fn canonical_rel_path_should_reject_invalid_inputs() {
        let invalid = [
            ("", PathError::Empty),
            ("a\0b", PathError::ControlChar),
            ("a\nb", PathError::ControlChar),
            ("/etc/passwd", PathError::LeadingOrTrailingSeparator),
            ("dir/", PathError::LeadingOrTrailingSeparator),
            ("a//b", PathError::EmptySegment),
            (".", PathError::TraversalSegment),
            ("../secret", PathError::TraversalSegment),
            ("a/../b", PathError::TraversalSegment),
            ("C:/Users/alice", PathError::DrivePrefix),
            ("c:relative.txt", PathError::DrivePrefix),
            (r"\\server\share\file", PathError::UncPrefix),
            ("//server/share/file", PathError::UncPrefix),
            ("CON", PathError::ReservedDeviceName),
            ("dir/nul.json", PathError::ReservedDeviceName),
            ("com1.txt", PathError::ReservedDeviceName),
            ("lpt9", PathError::ReservedDeviceName),
            ("prn .txt", PathError::ReservedDeviceName),
        ];

        for (raw, expected) in invalid {
            assert_eq!(
                CanonicalRelPath::parse(raw),
                Err(expected),
                "unexpected result for {raw:?}"
            );
        }
    }

    #[test]
    fn canonical_rel_path_should_allow_com10_and_dotfiles() -> Result<(), PathError> {
        assert_eq!(CanonicalRelPath::parse("COM10")?.as_str(), "COM10");
        assert_eq!(
            CanonicalRelPath::parse(".claude.json")?.extension(),
            Some("json")
        );
        assert_eq!(CanonicalRelPath::parse(".env")?.extension(), None);
        Ok(())
    }

    #[test]
    fn case_fold_key_should_collide_across_case_variants() -> Result<(), PathError> {
        let lower = CanonicalRelPath::parse(".claude/settings.json")?.case_fold_key();
        let upper = CanonicalRelPath::parse(".CLAUDE/SETTINGS.JSON")?.case_fold_key();
        assert_eq!(lower, upper);
        Ok(())
    }

    #[test]
    fn profile_slug_should_validate_strict_ascii() {
        assert!(ProfileSlug::parse("default").is_ok());
        assert!(ProfileSlug::parse("a").is_ok());
        assert!(ProfileSlug::parse("0_work-1").is_ok());
        assert!(ProfileSlug::parse("").is_err());
        assert!(ProfileSlug::parse("-bad").is_err());
        assert!(ProfileSlug::parse("_bad").is_err());
        assert!(ProfileSlug::parse("Bad").is_err());
        assert!(ProfileSlug::parse("bad;rm").is_err());
        assert!(ProfileSlug::parse("bad space").is_err());
        assert!(ProfileSlug::parse(&"a".repeat(33)).is_err());
        assert!(ProfileSlug::parse(&"a".repeat(32)).is_ok());
    }

    #[test]
    fn snapshot_id_should_validate_calendar_and_hex() -> Result<(), SnapshotIdError> {
        let id = SnapshotId::parse("snap_20261225T052710Z_a1b2c3d4")?;
        assert_eq!(id.timestamp_utc(), "20261225T052710Z");
        assert_eq!(id.hash_suffix(), "a1b2c3d4");
        assert!(SnapshotId::parse("snap_20240229T000000Z_00000000").is_ok());
        assert!(SnapshotId::parse("snap_20250229T000000Z_00000000").is_err());
        assert!(SnapshotId::parse("snap_20261301T000000Z_00000000").is_err());
        assert!(SnapshotId::parse("snap_20261225T240000Z_00000000").is_err());
        assert!(SnapshotId::parse("snap_20261225T052710Z_A1B2C3D4").is_err());
        assert!(SnapshotId::parse("snap_20261225T052710Z_a1b2c3").is_err());
        assert!(SnapshotId::parse("other_20261225T052710Z_a1b2c3d4").is_err());
        Ok(())
    }

    #[test]
    fn blob_digest_should_round_trip_hex() -> Result<(), DigestError> {
        let digest = BlobDigest::sha256([0xab; 32]);
        let hex = digest.to_hex();
        let parsed = BlobDigest::parse_hex(HashAlgorithm::Sha256, &hex)?;
        assert_eq!(parsed, digest);
        assert_eq!(parsed.short_hex8(), "abababab");
        assert_eq!(parsed.short_hex16(), "abababababababab");
        assert!(BlobDigest::parse_hex(HashAlgorithm::Sha256, "abcd").is_err());
        assert!(BlobDigest::parse_hex(HashAlgorithm::Sha256, &"AB".repeat(32)).is_err());
        Ok(())
    }

    #[test]
    fn restore_token_should_enforce_expiry_and_exact_match() {
        let fp = BlobDigest::sha256([1; 32]);
        let token = RestoreToken::from_digest(&BlobDigest::sha256([2; 32]), 1_000, fp);
        assert!(token.as_str().starts_with("ctok_"));
        assert_eq!(token.as_str().len(), 21);
        assert!(!token.is_expired(999));
        assert!(token.is_expired(1_000));
        assert!(token.matches(token.as_str()));
        assert!(!token.matches("ctok_0000000000000000"));
        assert!(!token.matches("short"));
    }

    #[test]
    fn secret_bytes_should_redact_debug_output() {
        let secret = SecretBytes::new(b"super-secret-token".to_vec());
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        assert_eq!(mask_secret(), "[REDACTED]");
        assert_eq!(secret.len(), 18);
        assert!(!secret.is_empty());
    }

    #[test]
    fn verified_root_should_reject_empty_and_nul() {
        assert!(VerifiedRoot::from_checked_string(String::new()).is_err());
        assert!(VerifiedRoot::from_checked_string("/tmp/a\0b".to_owned()).is_err());
        assert!(VerifiedRoot::from_checked_string("/tmp/root".to_owned()).is_ok());
    }

    #[test]
    fn manifest_should_derive_credential_flags_from_entries()
    -> Result<(), Box<dyn std::error::Error>> {
        let id = SnapshotId::parse("snap_20261225T052710Z_01234567")?;
        let entry = ManifestEntry {
            path: CanonicalRelPath::parse(".claude/.credentials.json")?,
            meta: EntryMeta {
                size: 10,
                mode: 0o600,
                mtime_unix: 1,
                kind: EntryKind::Regular,
                digest: None,
            },
            sensitivity: SensitivityClass::CredentialFile {
                rule: Cow::Borrowed("auth-file"),
            },
            rotating_auth: true,
        };
        let manifest = SnapshotManifest::new(id, 100, SnapshotReason::Manual, vec![entry]);
        assert!(manifest.contains_credentials());
        assert!(manifest.contains_rotating_auth());
        Ok(())
    }

    #[test]
    fn types_accessors_and_error_paths_cover_edge_cases() {
        let root = VerifiedRoot::from_checked_string("/tmp/bak-root".to_owned()).unwrap();
        assert_eq!(root.as_str(), "/tmp/bak-root");
        assert_eq!(root.as_ref(), "/tmp/bak-root");

        let empty_secret = SecretBytes::new(Vec::new());
        assert!(empty_secret.is_empty());
        assert_eq!(empty_secret.len(), 0);
        let non_empty = SecretBytes::new(b"abc".to_vec());
        assert!(!non_empty.is_empty());
        assert_eq!(non_empty.len(), 3);
        assert_eq!(non_empty.as_bytes(), b"abc");

        assert!(SnapshotId::parse("snap_20260229T000000Z_abcdef12").is_err());
        assert!(SnapshotId::parse("snap_20240229T235959Z_abcdef12").is_ok());
        assert!(SnapshotId::parse("snap_20260431T000000Z_abcdef12").is_err());
        assert!(SnapshotId::parse("snap_20260101T240000Z_abcdef12").is_err());
        assert!(SnapshotId::parse("snap_2026abcdT000000Z_abcdef12").is_err());
        assert!(SnapshotId::parse("snap_20260101_000000Z_abcdef12").is_err());

        let fp = BlobDigest::sha256([0xAB; 32]);
        assert_eq!(fp.short_hex8(), "abababab");
        assert!(BlobDigest::parse_hex(HashAlgorithm::Sha256, "ABCD").is_err());
        assert!(BlobDigest::parse_hex(HashAlgorithm::Sha256, &"z".repeat(64)).is_err());
        let tok = RestoreToken::from_digest(&fp, 1_000, fp);
        assert_eq!(tok.live_fingerprint(), &fp);
        assert!(!tok.matches("ctok_short"));
        assert!(!tok.matches("ctok_0000000000000000"));

        let path = CanonicalRelPath::parse("settings.json").unwrap();
        assert_eq!(path.parent(), None);
        assert_eq!(path.file_name(), "settings.json");
        assert_eq!(path.extension(), Some("json"));
    }

    proptest! {
        #[test]
        fn canonical_rel_path_rejects_parent_traversal_anywhere(
            prefix in "[a-z0-9_]{1,8}",
            suffix in "[a-z0-9_]{1,8}",
        ) {
            prop_assume!(!is_windows_reserved_name(&prefix) && !is_windows_reserved_name(&suffix));
            let slash = format!("{prefix}/../{suffix}");
            let backslash = format!(r"{prefix}\..\{suffix}");
            prop_assert_eq!(CanonicalRelPath::parse(&slash), Err(PathError::TraversalSegment));
            prop_assert_eq!(CanonicalRelPath::parse(&backslash), Err(PathError::TraversalSegment));
        }

        #[test]
        fn canonical_rel_path_rejects_reserved_device_names_with_any_ext(
            dev in prop::sample::select(vec![
                "con", "prn", "aux", "nul", "COM1", "COM9", "LPT1", "LPT9"
            ]),
            ext in "[a-z]{1,4}",
        ) {
            let candidate = format!("dir/{dev}.{ext}");
            prop_assert_eq!(CanonicalRelPath::parse(&candidate), Err(PathError::ReservedDeviceName));
        }

        #[test]
        fn profile_slug_accepts_only_valid_pattern(raw in "[a-z0-9_-]{1,32}") {
            let ok = raw.as_bytes()[0].is_ascii_lowercase() || raw.as_bytes()[0].is_ascii_digit();
            prop_assert_eq!(ProfileSlug::parse(&raw).is_ok(), ok);
        }

        #[test]
        fn snapshot_id_round_trips_valid_values(
            year in 1970u32..=2099,
            month in 1u32..=12,
            day in 1u32..=28,
            hour in 0u32..=23,
            minute in 0u32..=59,
            second in 0u32..=59,
            hash in "[0-9a-f]{8}",
        ) {
            let ts = format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z");
            let id = SnapshotId::new(&ts, &hash).unwrap();
            let reparsed = SnapshotId::parse(id.as_str()).unwrap();
            prop_assert_eq!(reparsed, id);
        }

        #[test]
        fn case_fold_key_matches_ascii_case_swaps(
            seg1 in "[a-z]{1,8}",
            seg2 in "[a-z]{1,8}",
        ) {
            prop_assume!(!is_windows_reserved_name(&seg1) && !is_windows_reserved_name(&seg2));
            let lower = CanonicalRelPath::parse(&format!("{seg1}/{seg2}.json")).unwrap();
            let upper = CanonicalRelPath::parse(&format!(
                "{}/{}.JSON",
                seg1.to_ascii_uppercase(),
                seg2.to_ascii_uppercase()
            )).unwrap();
            prop_assert_eq!(lower.case_fold_key(), upper.case_fold_key());
        }
    }
}
