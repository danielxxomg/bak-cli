//! Pure unified diff generation with binary detection, credential masking, and payload caps.

use bak_core::{
    CanonicalRelPath, DiffStatus, EntryKind, EntryMeta, SensitivityClass, classify_path,
    mask_secret,
};
use similar::{ChangeTag, TextDiff};

use crate::ops::sha256_bytes;

/// Maximum total byte budget across a serialized diff response payload (64 KiB).
pub const MAX_DIFF_PAYLOAD_BYTES: usize = 64 * 1024;

/// Default maximum unified diff lines emitted per file.
pub const DEFAULT_DIFF_MAX_LINES: usize = 200;

const CONTEXT_RADIUS: usize = 3;
const ENTRY_METADATA_OVERHEAD_BYTES: usize = 128;

/// Structured diff summary for a single file path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    /// Canonical relative path being compared.
    pub path: CanonicalRelPath,
    /// Exhaustive diff status (never leaks secret bytes).
    pub status: DiffStatus,
    /// `true` when either side contains NUL bytes or invalid UTF-8.
    pub binary: bool,
    /// `true` when content was suppressed by credential policy.
    pub redacted: bool,
    /// `true` when hunks were clipped by `max_lines` or [`cap_diff_payload`].
    pub truncated: bool,
    /// Byte size of the resulting content (or previous content when removed).
    pub size_bytes: Option<u64>,
    /// Short 8-character lowercase SHA-256 hex prefix for metadata-only reporting.
    pub sha256_prefix: Option<String>,
    /// Unified diff text, `[REDACTED]`, or `None` for binary/unchanged entries.
    pub hunks: Option<String>,
    /// Count of added lines (zero for redacted/binary/unchanged entries).
    pub lines_added: usize,
    /// Count of removed lines (zero for redacted/binary/unchanged entries).
    pub lines_removed: usize,
}

/// Computes a safe unified diff for two byte slices using path-based credential masking.
///
/// Always masks Tier-0, Tier-1, and detected-secret entries (`show_secrets = false`).
#[must_use]
pub fn diff_bytes(
    path: &CanonicalRelPath,
    before: &[u8],
    after: &[u8],
    max_lines: usize,
) -> FileDiff {
    let sensitivity = classify_path(path, &[]);
    diff_bytes_with_policy(
        path,
        Some(before),
        Some(after),
        &sensitivity,
        false,
        max_lines,
    )
}

/// Computes a unified diff with explicit entry presence, sensitivity class, and masking flag.
#[must_use]
pub fn diff_bytes_with_policy(
    path: &CanonicalRelPath,
    before: Option<&[u8]>,
    after: Option<&[u8]>,
    sensitivity: &SensitivityClass,
    show_secrets: bool,
    max_lines: usize,
) -> FileDiff {
    if !show_secrets && let Some(rule) = redacted_rule(sensitivity) {
        return redacted_diff(path, rule);
    }

    let (status, primary_bytes, old_slice, new_slice) = match (before, after) {
        (None, None) => return empty_unchanged_diff(path),
        (None, Some(a)) => (
            DiffStatus::Added {
                after: meta_for_bytes(a),
            },
            a,
            &[][..],
            a,
        ),
        (Some(b), None) => (
            DiffStatus::Removed {
                before: meta_for_bytes(b),
            },
            b,
            b,
            &[][..],
        ),
        (Some(b), Some(a)) if b == a => return unchanged_diff(path, a),
        (Some(b), Some(a)) => (
            DiffStatus::Modified {
                before: meta_for_bytes(b),
                after: meta_for_bytes(a),
            },
            a,
            b,
            a,
        ),
    };

    build_content_diff(path, status, primary_bytes, old_slice, new_slice, max_lines)
}

fn redacted_rule(sensitivity: &SensitivityClass) -> Option<std::borrow::Cow<'static, str>> {
    match sensitivity {
        SensitivityClass::CredentialFile { rule }
        | SensitivityClass::DetectedSecret { rule }
        | SensitivityClass::AlwaysExcluded { rule } => Some(rule.clone()),
        SensitivityClass::Clean => None,
    }
}

fn redacted_diff(path: &CanonicalRelPath, rule: std::borrow::Cow<'static, str>) -> FileDiff {
    FileDiff {
        path: path.clone(),
        status: DiffStatus::SkippedCredential { rule },
        binary: false,
        redacted: true,
        truncated: false,
        size_bytes: None,
        sha256_prefix: None,
        hunks: Some(mask_secret().to_owned()),
        lines_added: 0,
        lines_removed: 0,
    }
}

fn empty_unchanged_diff(path: &CanonicalRelPath) -> FileDiff {
    FileDiff {
        path: path.clone(),
        status: DiffStatus::Unchanged,
        binary: false,
        redacted: false,
        truncated: false,
        size_bytes: Some(0),
        sha256_prefix: None,
        hunks: None,
        lines_added: 0,
        lines_removed: 0,
    }
}

fn unchanged_diff(path: &CanonicalRelPath, bytes: &[u8]) -> FileDiff {
    let digest = sha256_bytes(bytes);
    FileDiff {
        path: path.clone(),
        status: DiffStatus::Unchanged,
        binary: is_binary(bytes),
        redacted: false,
        truncated: false,
        size_bytes: Some(bytes.len() as u64),
        sha256_prefix: Some(digest.short_hex8()),
        hunks: None,
        lines_added: 0,
        lines_removed: 0,
    }
}

fn build_content_diff(
    path: &CanonicalRelPath,
    status: DiffStatus,
    primary_bytes: &[u8],
    old_slice: &[u8],
    new_slice: &[u8],
    max_lines: usize,
) -> FileDiff {
    let primary_digest = sha256_bytes(primary_bytes);
    let size_bytes = Some(primary_bytes.len() as u64);
    let sha256_prefix = Some(primary_digest.short_hex8());

    let (Ok(old_text), Ok(new_text)) = (
        validate_utf8_no_nul(old_slice),
        validate_utf8_no_nul(new_slice),
    ) else {
        return FileDiff {
            path: path.clone(),
            status,
            binary: true,
            redacted: false,
            truncated: false,
            size_bytes,
            sha256_prefix,
            hunks: None,
            lines_added: 0,
            lines_removed: 0,
        };
    };

    let diff = TextDiff::from_lines(old_text, new_text);
    let mut lines_added = 0usize;
    let mut lines_removed = 0usize;
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Insert => lines_added += 1,
            ChangeTag::Delete => lines_removed += 1,
            ChangeTag::Equal => {}
        }
    }

    let old_header = format!("a/{}", path.as_str());
    let new_header = format!("b/{}", path.as_str());
    let unified = diff
        .unified_diff()
        .context_radius(CONTEXT_RADIUS)
        .header(&old_header, &new_header)
        .to_string();

    let (hunks, truncated) = if unified.is_empty() {
        (None, false)
    } else {
        let (clipped, was_truncated) = clip_lines(&unified, max_lines);
        (Some(clipped), was_truncated)
    };

    FileDiff {
        path: path.clone(),
        status,
        binary: false,
        redacted: false,
        truncated,
        size_bytes,
        sha256_prefix,
        hunks,
        lines_added,
        lines_removed,
    }
}

/// Enforces a total byte ceiling across `files` by clipping or dropping unredacted hunks.
///
/// Redaction markers (`[REDACTED]`) are never partially sliced.
/// Returns `true` if any file diff was truncated.
pub fn cap_diff_payload(files: &mut [FileDiff], max_bytes: usize) -> bool {
    let mut remaining = max_bytes;
    let mut any_truncated = false;

    for file in files {
        let overhead = file
            .path
            .as_str()
            .len()
            .saturating_add(ENTRY_METADATA_OVERHEAD_BYTES);
        remaining = remaining.saturating_sub(overhead);

        // Preserve redaction markers intact so callers never see partial tokens.
        if file.redacted {
            if let Some(ref marker) = file.hunks {
                remaining = remaining.saturating_sub(marker.len());
            }
            continue;
        }

        let Some(ref hunk_text) = file.hunks else {
            continue;
        };

        if hunk_text.len() <= remaining {
            remaining -= hunk_text.len();
        } else if remaining == 0 {
            file.hunks = None;
            file.truncated = true;
            any_truncated = true;
        } else {
            let cut = hunk_text.floor_char_boundary(remaining);
            let clipped = hunk_text[..cut].to_owned();
            file.hunks = if clipped.is_empty() {
                None
            } else {
                Some(clipped)
            };
            file.truncated = true;
            any_truncated = true;
            remaining = 0;
        }
    }

    any_truncated
}

fn validate_utf8_no_nul(bytes: &[u8]) -> Result<&str, ()> {
    if bytes.contains(&0) {
        return Err(());
    }
    std::str::from_utf8(bytes).map_err(|_| ())
}

fn is_binary(bytes: &[u8]) -> bool {
    validate_utf8_no_nul(bytes).is_err()
}

fn meta_for_bytes(bytes: &[u8]) -> EntryMeta {
    EntryMeta {
        size: bytes.len() as u64,
        mode: 0o600,
        mtime_unix: 0,
        kind: EntryKind::Regular,
        digest: Some(sha256_bytes(bytes)),
    }
}

fn clip_lines(text: &str, max_lines: usize) -> (String, bool) {
    if max_lines == 0 {
        return (String::new(), !text.is_empty());
    }

    let mut out = String::new();
    let mut truncated = false;

    for (count, segment) in text.split_inclusive('\n').enumerate() {
        if count == max_lines {
            truncated = true;
            break;
        }
        out.push_str(segment);
    }

    (out, truncated)
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::*;

    fn rel(raw: &str) -> CanonicalRelPath {
        CanonicalRelPath::parse(raw).unwrap()
    }

    #[test]
    fn diff_bytes_with_policy_covers_absent_added_removed_unchanged_and_binary() {
        let p = rel(".config/opencode/opencode.json");

        let none_none = diff_bytes_with_policy(&p, None, None, &SensitivityClass::Clean, false, 10);
        assert_eq!(none_none.status, DiffStatus::Unchanged);
        assert_eq!(none_none.size_bytes, Some(0));
        assert!(none_none.sha256_prefix.is_none());

        let same = diff_bytes_with_policy(
            &p,
            Some(b"same\n"),
            Some(b"same\n"),
            &SensitivityClass::Clean,
            false,
            10,
        );
        assert_eq!(same.status, DiffStatus::Unchanged);
        assert_eq!(same.size_bytes, Some(5));
        assert!(same.sha256_prefix.is_some());

        let added = diff_bytes_with_policy(
            &p,
            None,
            Some(b"hello\n"),
            &SensitivityClass::Clean,
            false,
            10,
        );
        assert!(matches!(added.status, DiffStatus::Added { .. }));
        assert_eq!(added.lines_added, 1);

        let removed = diff_bytes_with_policy(
            &p,
            Some(b"gone\n"),
            None,
            &SensitivityClass::Clean,
            false,
            10,
        );
        assert!(matches!(removed.status, DiffStatus::Removed { .. }));
        assert_eq!(removed.lines_removed, 1);

        let bin = diff_bytes_with_policy(
            &p,
            Some(&[0, 1, 2]),
            Some(&[0, 1, 3]),
            &SensitivityClass::Clean,
            false,
            10,
        );
        assert!(bin.binary);
        assert!(bin.hunks.is_none());

        let invalid_utf8 = diff_bytes_with_policy(
            &p,
            Some(&[0xff, 0xfe]),
            Some(b"ok"),
            &SensitivityClass::Clean,
            false,
            10,
        );
        assert!(invalid_utf8.binary);

        let zero_clip = diff_bytes_with_policy(
            &p,
            Some(b"a\n"),
            Some(b"b\n"),
            &SensitivityClass::Clean,
            false,
            0,
        );
        assert!(zero_clip.truncated);
        assert_eq!(zero_clip.hunks.as_deref(), Some(""));

        let unredacted = diff_bytes_with_policy(
            &p,
            Some(b"old\n"),
            Some(b"new\n"),
            &SensitivityClass::DetectedSecret {
                rule: Cow::Borrowed("test-rule"),
            },
            true,
            10,
        );
        assert!(!unredacted.redacted);
        assert!(unredacted.hunks.is_some());
    }

    #[test]
    fn cap_diff_payload_preserves_redaction_and_truncates_remaining_hunks() {
        let p = rel(".config/opencode/a.json");
        let redacted = diff_bytes_with_policy(
            &p,
            Some(b"s1"),
            Some(b"s2"),
            &SensitivityClass::CredentialFile {
                rule: Cow::Borrowed("cred"),
            },
            false,
            10,
        );
        let modified_one = diff_bytes(&p, b"old\nline\n", b"new\nline\n", 50);
        let modified_two = diff_bytes(&p, b"x\n", b"y\n", 50);

        let mut files = vec![redacted, modified_one, modified_two];
        let truncated = cap_diff_payload(&mut files, 330);
        assert!(truncated);
        assert_eq!(files[0].hunks.as_deref(), Some(mask_secret()));
        assert!(!files[0].truncated);
        assert!(files[1].truncated || files[2].truncated);
    }
}
