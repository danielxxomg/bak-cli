//! Defense-in-depth redaction and payload-bounding guards for MCP tool responses.

use bak_core::{CanonicalRelPath, SensitivityClass, classify_path, is_rotating_auth};

use crate::dto::{DiffData, DiffStatusDto, FileDiffDto, RestoreData, RestorePhaseDto};

/// Canonical marker emitted for every credential-flagged file in MCP diff output.
pub const MCP_REDACTED_DIFF_MARKER: &str = "[REDACTED: credential file excluded from MCP output]";

/// Maximum per-file diff lines allowed in MCP responses (`schemas/v1/diff.schema.json`).
pub const MAX_MCP_DIFF_LINES: u32 = 200;

/// Maximum serialized JSON payload size in bytes for MCP diff responses (64 KiB).
pub const MAX_MCP_DIFF_PAYLOAD_BYTES: usize = 65_536;

/// Returns `true` when `raw_path` matches Tier 0, Tier 1, or rotating-auth rules.
///
/// Fails closed (returns `true`) if the path cannot be parsed into a canonical relative
/// path after stripping leading separators, so malformed paths never bypass redaction.
#[must_use]
pub fn is_sensitive_path(raw_path: &str) -> bool {
    let parsed = CanonicalRelPath::parse(raw_path).or_else(|_| {
        let normalized = raw_path
            .replace('\\', "/")
            .trim_start_matches('/')
            .to_owned();
        CanonicalRelPath::parse(&normalized)
    });

    match parsed {
        Ok(rel) => {
            is_rotating_auth(&rel) || !matches!(classify_path(&rel, &[]), SensitivityClass::Clean)
        }
        Err(_) => true,
    }
}

/// Applies unconditional credential redaction, line clipping, and the 64 KiB cap to `data`.
pub(crate) fn sanitize_diff_data(data: &mut DiffData, effective_max_lines: u32) {
    let cap_lines = effective_max_lines.clamp(1, MAX_MCP_DIFF_LINES);
    data.max_lines = data.max_lines.clamp(1, cap_lines);

    for file in &mut data.files {
        if is_credential_diff_entry(file) {
            redact_file_diff(file);
        } else if let Some(hunk) = file.hunk.as_deref()
            && let Some(clipped) = clip_hunk_lines(hunk, cap_lines as usize)
        {
            file.hunk = Some(clipped);
            data.truncated = true;
        }
    }

    enforce_payload_cap(data);
}

/// Applies defense-in-depth metadata sanitization to `bak_restore_preview` / `bak_restore`.
pub(crate) fn sanitize_restore_data(data: &mut RestoreData) {
    for file in &mut data.files {
        if is_sensitive_path(&file.path) {
            file.is_credential = true;
        }
    }

    if data.phase == RestorePhaseDto::Preview {
        data.safety_snapshot_id = None;
        data.restored_count = 0;
    } else {
        data.confirm_token = None;
        data.expires_at = None;
    }
}

fn is_credential_diff_entry(file: &FileDiffDto) -> bool {
    file.redacted
        || file.status == DiffStatusDto::SkippedCredential
        || is_sensitive_path(&file.path)
}

fn redact_file_diff(file: &mut FileDiffDto) {
    file.redacted = true;
    file.hunk = Some(MCP_REDACTED_DIFF_MARKER.to_owned());
    file.lines_added = 0;
    file.lines_removed = 0;
    file.sha256_prefix = None;
}

fn clip_hunk_lines(hunk: &str, max_lines: usize) -> Option<String> {
    let mut lines = hunk.lines();
    let mut kept = Vec::new();
    let mut exceeded = false;

    for line in &mut lines {
        if kept.len() == max_lines {
            exceeded = true;
            break;
        }
        kept.push(line);
    }

    if !exceeded {
        return None;
    }

    Some(kept.join("\n"))
}

fn enforce_payload_cap(data: &mut DiffData) {
    while serialized_size(data) > MAX_MCP_DIFF_PAYLOAD_BYTES {
        let Some(entry) = data
            .files
            .iter_mut()
            .rev()
            .find(|file| !file.redacted && file.hunk.is_some())
        else {
            break;
        };
        entry.hunk = None;
        data.truncated = true;
    }
}

fn serialized_size(data: &DiffData) -> usize {
    serde_json::to_vec(data).map_or(usize::MAX, |bytes| bytes.len())
}
