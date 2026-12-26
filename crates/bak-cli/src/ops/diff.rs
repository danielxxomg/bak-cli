//! Bounded unified diff use case across snapshots and live config.

use super::{
    DiffInput, DiffOutcome, DiffStatusOutcome, DiffTargetInput, FileDiffOutcome, MAX_DIFF_LINES,
    UseCaseOutput,
};
use std::collections::{BTreeMap, BTreeSet};

use bak_cas::{
    FileDiff, FlatCasStore, LightweightScanner, MAX_DIFF_PAYLOAD_BYTES, cap_diff_payload,
    diff_bytes_with_policy, sha256_bytes,
};
use bak_core::{
    AppConfig, CanonicalRelPath, CaseFoldKey, DiffStatus, EntryKind, SensitivityClass, SnapshotId,
};
use zeroize::Zeroizing;

use crate::app::AppContext;
use crate::collect::{agent_for_path, collect_authored_entries};
use crate::wire::{CLI_REDACTED_MARKER, CliError, ErrorCode};

/// Executes the delivery-agnostic diff query (strictly read-only).
///
/// Hard-blocks `show_secrets` whenever `interactive_tty` is `false`.
///
/// # Errors
///
/// Returns [`CliError`] on invalid range/path/ref, policy block (`exit 4`), or store read failure.
#[expect(
    clippy::too_many_lines,
    reason = "diff orchestrates refs, scanning, redaction, and payload caps"
)]
pub(crate) fn use_case_diff(
    ctx: &AppContext,
    input: &DiffInput,
) -> Result<UseCaseOutput<DiffOutcome>, CliError> {
    if input.max_lines == 0 || input.max_lines > MAX_DIFF_LINES {
        return Err(CliError::validation(format!(
            "diff: max_lines must be between 1 and {MAX_DIFF_LINES}"
        )));
    }
    if input.show_secrets && !input.interactive_tty {
        return Err(CliError::credential_blocked(
            "diff: --show-secrets is forbidden in --json or non-interactive output",
            Some("run bak diff --show-secrets directly in an interactive terminal".to_owned()),
        ));
    }

    let filter_path = match input.path.as_deref() {
        Some(raw) => Some(
            CanonicalRelPath::parse(raw)
                .map_err(|err| CliError::validation(format!("diff path: {err}")))?,
        ),
        None => None,
    };

    let config = ctx.load_config_readonly()?;
    let store_opt = ctx.open_store_readonly()?;
    let latest_id = match store_opt.as_ref() {
        Some(store) => store
            .list_manifests(&ctx.fs, 1, None)?
            .manifests
            .into_iter()
            .next()
            .map(|m| m.snapshot_id),
        None => None,
    };

    let from_ref = match input.from.as_ref() {
        None => latest_id.map(DiffSide::Snapshot),
        Some(DiffTargetInput::Live) => Some(DiffSide::Live),
        Some(DiffTargetInput::Snapshot(raw)) => {
            let id = SnapshotId::parse(raw)
                .map_err(|err| CliError::validation(format!("diff from: {err}")))?;
            Some(DiffSide::Snapshot(id))
        }
    };
    let to_ref = match &input.to {
        DiffTargetInput::Live => DiffSide::Live,
        DiffTargetInput::Snapshot(raw) => {
            let id = SnapshotId::parse(raw)
                .map_err(|err| CliError::validation(format!("diff to: {err}")))?;
            DiffSide::Snapshot(id)
        }
    };

    let from_map = load_side_entries(ctx, store_opt.as_ref(), &config, from_ref.as_ref())?;
    let to_map = load_side_entries(ctx, store_opt.as_ref(), &config, Some(&to_ref))?;

    let mut all_keys: BTreeSet<CaseFoldKey> = BTreeSet::new();
    all_keys.extend(from_map.keys().cloned());
    all_keys.extend(to_map.keys().cloned());

    let scanner = LightweightScanner::new();
    let mut diffs: Vec<FileDiff> = Vec::new();
    let mut redacted_count = 0usize;

    for key in all_keys {
        let before = from_map.get(&key);
        let after = to_map.get(&key);
        let path = after.or(before).map(|e| e.path.clone()).ok_or_else(|| {
            CliError::new(ErrorCode::IoError, "diff: missing path entry", false, None)
        })?;
        if let Some(ref want) = filter_path
            && path.case_fold_key() != want.case_fold_key()
        {
            continue;
        }
        let file_diff = build_single_diff(
            &path,
            before,
            after,
            &scanner,
            input.show_secrets,
            input.max_lines as usize,
        );
        if filter_path.is_none() && matches!(file_diff.status, DiffStatus::Unchanged) {
            continue;
        }
        if file_diff.redacted {
            redacted_count += 1;
        }
        diffs.push(file_diff);
    }

    let payload_truncated = cap_diff_payload(&mut diffs, MAX_DIFF_PAYLOAD_BYTES);
    let mut any_truncated = payload_truncated;
    let mut files = Vec::with_capacity(diffs.len());
    for diff in diffs {
        if diff.truncated {
            any_truncated = true;
        }
        let status = match diff.status {
            DiffStatus::Added { .. } => DiffStatusOutcome::Added,
            DiffStatus::Removed { .. } => DiffStatusOutcome::Removed,
            DiffStatus::Modified { .. } => DiffStatusOutcome::Modified,
            DiffStatus::TypeChanged { .. } => DiffStatusOutcome::TypeChanged,
            DiffStatus::SkippedCredential { .. } => DiffStatusOutcome::SkippedCredential,
            DiffStatus::Unchanged => DiffStatusOutcome::Unchanged,
        };
        let hunk = if input.stat_only {
            None
        } else if diff.redacted {
            Some(CLI_REDACTED_MARKER.to_owned())
        } else {
            diff.hunks
        };
        files.push(FileDiffOutcome {
            agent: agent_for_path(&diff.path).map(str::to_owned),
            path: diff.path.as_str().to_owned(),
            status,
            binary: diff.binary,
            redacted: diff.redacted,
            size_bytes: if diff.redacted { None } else { diff.size_bytes },
            sha256_prefix: if diff.redacted {
                None
            } else {
                diff.sha256_prefix
            },
            hunk,
            lines_added: if diff.redacted {
                0
            } else {
                diff.lines_added as u64
            },
            lines_removed: if diff.redacted {
                0
            } else {
                diff.lines_removed as u64
            },
        });
    }

    let mut warnings = Vec::new();
    if redacted_count > 0 {
        warnings.push(format!(
            "{redacted_count} credential-flagged file(s) redacted from diff output"
        ));
    }

    Ok(UseCaseOutput::with_warnings(
        DiffOutcome {
            from: from_ref.map(DiffSide::wire_string),
            to: to_ref.wire_string(),
            stat_only: input.stat_only,
            max_lines: input.max_lines,
            truncated: any_truncated,
            files,
        },
        warnings,
    ))
}

/// Executes `bak diff` (strictly read-only).
///
/// Hard-blocks `--show-secrets` whenever `--json` is requested or stdout is not an interactive TTY.
///
/// # Errors
///
enum DiffSide {
    Snapshot(SnapshotId),
    Live,
}

impl DiffSide {
    fn wire_string(self) -> String {
        match self {
            Self::Snapshot(id) => id.as_str().to_owned(),
            Self::Live => "live".to_owned(),
        }
    }
}

struct SideEntry {
    path: CanonicalRelPath,
    kind: EntryKind,
    bytes: Option<Zeroizing<Vec<u8>>>,
}

fn load_side_entries(
    ctx: &AppContext,
    store_opt: Option<&FlatCasStore>,
    config: &AppConfig,
    side: Option<&DiffSide>,
) -> Result<BTreeMap<CaseFoldKey, SideEntry>, CliError> {
    let mut map = BTreeMap::new();
    match side {
        None => Ok(map),
        Some(DiffSide::Live) => {
            let collected = collect_authored_entries(ctx, config, None)?;
            for entry in collected.entries {
                let key = entry.canonical_path.case_fold_key();
                map.insert(
                    key,
                    SideEntry {
                        path: entry.canonical_path,
                        kind: entry.kind,
                        bytes: entry.bytes.map(Zeroizing::new),
                    },
                );
            }
            Ok(map)
        }
        Some(DiffSide::Snapshot(id)) => {
            let store = store_opt.ok_or_else(|| {
                CliError::env_missing("diff: snapshot store does not exist", None)
            })?;
            let manifest = store.get_manifest(&ctx.fs, id)?;
            for entry in manifest.entries {
                let bytes = match entry.kind {
                    bak_cas::StoredEntryKind::Regular => {
                        let digest = entry.digest.ok_or_else(|| {
                            CliError::new(
                                ErrorCode::CasCorrupt,
                                "diff: regular snapshot entry missing digest",
                                false,
                                None,
                            )
                        })?;
                        Some(Zeroizing::new(store.get_blob_verified(&ctx.fs, &digest)?))
                    }
                    bak_cas::StoredEntryKind::Symlink => None,
                };
                let key = entry.path.case_fold_key();
                map.insert(
                    key,
                    SideEntry {
                        path: entry.path.clone(),
                        kind: entry.to_entry_kind(),
                        bytes,
                    },
                );
            }
            Ok(map)
        }
    }
}

fn build_single_diff(
    path: &CanonicalRelPath,
    before: Option<&SideEntry>,
    after: Option<&SideEntry>,
    scanner: &LightweightScanner,
    show_secrets: bool,
    max_lines: usize,
) -> FileDiff {
    let before_bytes = before.and_then(|e| e.bytes.as_deref().map(Vec::as_slice));
    let after_bytes = after.and_then(|e| e.bytes.as_deref().map(Vec::as_slice));

    // Fast path: skip regex/entropy scanning for identical entries (avoids scanning large unchanged assets).
    if let (Some(b), Some(a)) = (before, after)
        && b.kind == a.kind
        && before_bytes == after_bytes
    {
        return FileDiff {
            path: path.clone(),
            status: DiffStatus::Unchanged,
            binary: false,
            redacted: false,
            truncated: false,
            size_bytes: None,
            sha256_prefix: None,
            hunks: None,
            lines_added: 0,
            lines_removed: 0,
        };
    }

    let sensitivity = if show_secrets {
        SensitivityClass::Clean
    } else {
        let after_class = scanner.scan_entry(path, after_bytes);
        if matches!(after_class, SensitivityClass::Clean) {
            scanner.scan_entry(path, before_bytes)
        } else {
            after_class
        }
    };

    if !show_secrets && !matches!(sensitivity, SensitivityClass::Clean) {
        return diff_bytes_with_policy(
            path,
            before_bytes,
            after_bytes,
            &sensitivity,
            false,
            max_lines,
        );
    }

    match (before.map(|e| &e.kind), after.map(|e| &e.kind)) {
        (Some(EntryKind::Regular), Some(after_kind @ EntryKind::Symlink { .. })) => FileDiff {
            path: path.clone(),
            status: DiffStatus::TypeChanged {
                before: EntryKind::Regular,
                after: after_kind.clone(),
            },
            binary: false,
            redacted: false,
            truncated: false,
            size_bytes: None,
            sha256_prefix: None,
            hunks: None,
            lines_added: 0,
            lines_removed: 0,
        },
        (Some(EntryKind::Symlink { target: t1 }), Some(EntryKind::Symlink { target: t2 })) => {
            diff_bytes_with_policy(
                path,
                Some(t1.as_bytes()),
                Some(t2.as_bytes()),
                &SensitivityClass::Clean,
                true,
                max_lines,
            )
        }
        (Some(before_kind @ EntryKind::Symlink { .. }), Some(EntryKind::Regular)) => FileDiff {
            path: path.clone(),
            status: DiffStatus::TypeChanged {
                before: before_kind.clone(),
                after: EntryKind::Regular,
            },
            binary: false,
            redacted: false,
            truncated: false,
            size_bytes: after_bytes.map(|b| b.len() as u64),
            sha256_prefix: after_bytes.map(|b| sha256_bytes(b).short_hex8()),
            hunks: None,
            lines_added: 0,
            lines_removed: 0,
        },
        _ => diff_bytes_with_policy(
            path,
            before_bytes,
            after_bytes,
            &sensitivity,
            show_secrets,
            max_lines,
        ),
    }
}
