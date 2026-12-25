//! Synchronous application handlers shared by CLI commands and `bak-mcp`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, IsTerminal, Read};
use std::path::Path;

use bak_cas::{
    AgeCipher, DEFAULT_MAX_BUNDLE_BYTES, FileDiff, FlatCasStore, LightweightScanner,
    MAX_DIFF_PAYLOAD_BYTES, RESTORE_TOKEN_TTL_SECONDS, SnapshotInputEntry, SnapshotOutcome,
    SnapshotRequest, cap_diff_payload, compute_live_fingerprint, create_snapshot,
    diff_bytes_with_policy, export_encrypted_bundle, export_plain_dir, format_rfc3339_utc,
    import_encrypted_bundle, sha256_bytes,
};
use bak_core::{
    AppConfig, BlobDigest, CanonicalRelPath, CaseFoldKey, CleanScanProof, CredentialExportAck,
    DecryptionSpec, DiffStatus, EncryptionSpec, EntryKind, EntryMeta, ExportEntry, ExportPlan,
    FsError, ImportLimits, RestorePlan, RestoreTarget, RestoreToken, SafeFs, ScheduleInterval,
    ScheduleStatus, Scheduler, SecretBytes, SensitivityClass, SnapshotId, SnapshotReason,
    SymlinkPolicy, classify_path, validate_relative_symlink_target,
};
use bak_os::{NativeScheduler, OsFs};
use serde_json::Value;
use zeroize::Zeroizing;

use crate::app::{AppContext, SchedulerMeta};
use crate::cli::{
    ConfigCommand, DiffArgs, ExportArgs, HookAgentArg, HookCommand, HookEventArgs, ImportArgs,
    IntervalArg, ListArgs, ReasonArg, RestoreArgs, ScheduleCommand, SnapArgs, UndoArgs,
};
use crate::collect::{
    LiveState, PendingTokenRecord, agent_for_path, collect_authored_entries, consume_pending_token,
    detect_tracked_agents, find_pending_token, match_watched_hook_path, read_live_state,
    remove_live_entry, resolve_live_location, save_pending_token, scan_symlinks_readonly,
    write_live_regular, write_live_symlink,
};
use crate::wire::{
    CLI_REDACTED_MARKER, CliError, CommandOutput, ConfigData, DiffData, DoctorCheckWire,
    DoctorData, ErrorCode, ExportData, FileDiffWire, HookDecision, HookInfoData, HookSnippetWire,
    LastSnapshotWire, ListData, OmarchyExclusionsWire, RestoreData, RestoreFileWire, ScheduleData,
    SchedulerWire, SecurityWire, SnapData, SnapshotSummaryWire, StatusData, WireCheckStatus,
    WireDiffStatus, WireRestoreAction, WireRestorePhase, WireSchedulerBackend, WireStatusState,
};

const MAX_HOOK_STDIN_BYTES: usize = 256 * 1024;
const MAX_PASSPHRASE_BYTES: usize = 4096;
const MAX_LIST_LIMIT: u32 = 200;
const MAX_DIFF_LINES: u32 = 200;
const MAX_LABEL_CHARS: usize = 128;
const SCHEDULER_LOCK_REL: &str = "state/store.lock";

/// Executes `bak status` (strictly read-only).
///
/// # Errors
///
/// Returns [`CliError`] if config loading, store inspection, or live comparison fails.
pub(crate) fn run_status(ctx: &AppContext) -> Result<CommandOutput<StatusData>, CliError> {
    let config = ctx.load_config_readonly()?;
    let tracked_agents = detect_tracked_agents(&ctx.paths);
    let mut warnings = Vec::new();
    if let Some(w) = AppContext::credential_warning(&config) {
        warnings.push(w);
    }

    let store_opt = ctx.open_store_readonly()?;
    let latest_manifest = match store_opt.as_ref() {
        Some(store) => store
            .list_manifests(&ctx.fs, 1, None)?
            .manifests
            .into_iter()
            .next(),
        None => None,
    };

    let (state, drifted_count, last_snapshot) = if let Some(ref manifest) = latest_manifest {
        let collected = collect_authored_entries(ctx, &config, None)?;
        let drifts = count_drifted_entries(&config, manifest, &collected.entries);
        let dedup_bytes = manifest.entries.iter().map(|e| e.size).sum();
        let last = LastSnapshotWire {
            id: manifest.snapshot_id.as_str().to_owned(),
            created_at: format_rfc3339_utc(manifest.created_at_unix)?,
            reason: manifest.reason.into(),
            file_count: manifest.entries.len() as u64,
            dedup_bytes,
            contains_credentials: manifest.contains_credentials,
        };
        let state = if drifts > 0 {
            WireStatusState::Drifted
        } else {
            WireStatusState::Clean
        };
        (state, drifts as u64, Some(last))
    } else {
        (WireStatusState::Uninitialized, 0, None)
    };

    let scheduler = inspect_scheduler_wire(ctx, &mut warnings);
    let security = SecurityWire {
        include_credentials: config.include_credentials,
        include_credentials_enabled_at: AppContext::format_enabled_at(&config),
        store_mode: ctx.store_mode(),
    };

    Ok(CommandOutput::with_warnings(
        StatusData {
            state,
            tracked_agents,
            drifted_count,
            last_snapshot,
            scheduler,
            security,
        },
        warnings,
    ))
}

/// Executes `bak snap`.
///
/// # Errors
///
/// Returns [`CliError`] on invalid label, lock busy, policy failure, or CAS I/O error.
pub(crate) fn run_snap(
    ctx: &AppContext,
    args: &SnapArgs,
) -> Result<CommandOutput<SnapData>, CliError> {
    let label = validate_label(args.label.as_deref())?;
    let reason = map_reason(args.reason);
    let config = ctx.load_config_readonly()?;
    let store = ctx.ensure_store()?;
    let _lock = acquire_store_lock(&store, ctx.fs)?;
    let now_unix = AppContext::now_unix();

    let collected = collect_authored_entries(ctx, &config, None)?;
    let inputs: Vec<SnapshotInputEntry> = collected
        .entries
        .into_iter()
        .map(crate::collect::CollectedEntry::into_snapshot_input)
        .collect();

    let outcome = create_snapshot(
        &store,
        &ctx.fs,
        SnapshotRequest {
            reason,
            label: label.as_deref(),
            now_unix,
            if_changed: args.if_changed,
            config: &config,
            entries: inputs,
        },
    )?;

    if reason == SnapshotReason::Scheduled && outcome.created {
        let mut meta = ctx.read_scheduler_meta().unwrap_or(SchedulerMeta {
            interval_seconds: None,
            last_run_unix: None,
        });
        meta.last_run_unix = Some(now_unix);
        let _ = ctx.write_scheduler_meta(&meta);
    }

    build_snap_output(
        ctx,
        &store,
        &config,
        reason,
        &outcome,
        collected.skipped_policy,
        collected.skipped_omarchy_symlinks,
    )
}

fn build_snap_output(
    ctx: &AppContext,
    store: &FlatCasStore,
    config: &AppConfig,
    reason: SnapshotReason,
    outcome: &SnapshotOutcome,
    skipped_policy: usize,
    skipped_omarchy: usize,
) -> Result<CommandOutput<SnapData>, CliError> {
    let mut warnings = Vec::new();
    if let Some(w) = AppContext::credential_warning(config) {
        warnings.push(w);
    }

    let (snapshot_id, contains_credentials) = if let Some(ref id) = outcome.snapshot_id {
        let has_creds = if outcome.created {
            store
                .get_manifest(&ctx.fs, id)
                .is_ok_and(|m| m.contains_credentials)
        } else {
            false
        };
        (Some(id.as_str().to_owned()), has_creds)
    } else {
        let latest = store
            .list_manifests(&ctx.fs, 1, None)?
            .manifests
            .into_iter()
            .next()
            .map(|m| m.snapshot_id.as_str().to_owned());
        (latest, false)
    };

    let skipped_count = outcome
        .skipped_credentials
        .saturating_add(outcome.skipped_always_excluded)
        .saturating_add(outcome.skipped_debounced)
        .saturating_add(skipped_policy)
        .saturating_add(skipped_omarchy) as u64;

    Ok(CommandOutput::with_warnings(
        SnapData {
            created: outcome.created,
            reason: reason.into(),
            snapshot_id,
            contains_credentials,
            skipped_count,
            dedup_bytes: if outcome.created {
                outcome.compressed_bytes_written
            } else {
                0
            },
        },
        warnings,
    ))
}

/// Executes `bak list` (strictly read-only).
///
/// # Errors
///
/// Returns [`CliError`] on invalid `limit`, invalid `cursor`, or manifest read error.
pub(crate) fn run_list(
    ctx: &AppContext,
    args: &ListArgs,
) -> Result<CommandOutput<ListData>, CliError> {
    if args.limit == 0 || args.limit > MAX_LIST_LIMIT {
        return Err(CliError::validation(format!(
            "list snapshots: limit must be between 1 and {MAX_LIST_LIMIT}"
        )));
    }
    let Some(store) = ctx.open_store_readonly()? else {
        return Ok(CommandOutput::new(ListData {
            limit: args.limit,
            next_cursor: None,
            snapshots: Vec::new(),
        }));
    };

    let target_len = args.limit as usize;
    let mut cursor = args.cursor.clone();
    let mut snapshots = Vec::new();
    let next_cursor: Option<String>;

    loop {
        let page = store.list_manifests(&ctx.fs, target_len, cursor.as_deref())?;
        let page_len = page.manifests.len();
        for manifest in page.manifests {
            let agents: Vec<String> = manifest
                .entries
                .iter()
                .filter_map(|e| agent_for_path(&e.path).map(str::to_owned))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            if let Some(ref want_agent) = args.agent
                && !agents.iter().any(|a| a == want_agent)
            {
                continue;
            }
            if snapshots.len() == target_len {
                next_cursor = snapshots.last().map(|s: &SnapshotSummaryWire| s.id.clone());
                return Ok(CommandOutput::new(ListData {
                    limit: args.limit,
                    next_cursor,
                    snapshots,
                }));
            }
            let dedup_bytes = manifest.entries.iter().map(|e| e.size).sum();
            snapshots.push(SnapshotSummaryWire {
                id: manifest.snapshot_id.as_str().to_owned(),
                created_at: format_rfc3339_utc(manifest.created_at_unix)?,
                reason: manifest.reason.into(),
                label: manifest.label,
                agents,
                file_count: manifest.entries.len() as u64,
                dedup_bytes,
                contains_credentials: manifest.contains_credentials,
                contains_rotating_auth: manifest.contains_rotating_auth,
            });
        }
        match page.next_cursor {
            Some(next) if page_len > 0 && args.agent.is_some() && snapshots.len() < target_len => {
                cursor = Some(next);
            }
            other => {
                next_cursor = other;
                break;
            }
        }
    }

    Ok(CommandOutput::new(ListData {
        limit: args.limit,
        next_cursor,
        snapshots,
    }))
}

/// Executes `bak diff` (strictly read-only).
///
/// Hard-blocks `--show-secrets` whenever `--json` is requested or stdout is not an interactive TTY.
///
/// # Errors
///
/// Returns [`CliError`] on invalid range/path/ref, policy block (`exit 4`), or store read failure.
#[expect(
    clippy::too_many_lines,
    reason = "diff orchestrates refs, scanning, redaction, and payload caps"
)]
pub(crate) fn run_diff(
    ctx: &AppContext,
    args: &DiffArgs,
    force_non_tty: bool,
) -> Result<CommandOutput<DiffData>, CliError> {
    if args.max_lines == 0 || args.max_lines > MAX_DIFF_LINES {
        return Err(CliError::validation(format!(
            "diff: max_lines must be between 1 and {MAX_DIFF_LINES}"
        )));
    }
    let is_tty = !force_non_tty && !args.json && io::stdout().is_terminal();
    if args.show_secrets && !is_tty {
        return Err(CliError::credential_blocked(
            "diff: --show-secrets is forbidden in --json or non-interactive output",
            Some("run bak diff --show-secrets directly in an interactive terminal".to_owned()),
        ));
    }

    let filter_path = match args.path.as_deref() {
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

    let from_ref = match args.from.as_deref() {
        None => latest_id.map(DiffSide::Snapshot),
        Some("live") => Some(DiffSide::Live),
        Some(raw) => {
            let id = SnapshotId::parse(raw)
                .map_err(|err| CliError::validation(format!("diff from: {err}")))?;
            Some(DiffSide::Snapshot(id))
        }
    };
    let to_ref = match args.to.as_deref() {
        None | Some("live") => DiffSide::Live,
        Some(raw) => {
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
            args.show_secrets,
            args.max_lines as usize,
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
            DiffStatus::Added { .. } => WireDiffStatus::Added,
            DiffStatus::Removed { .. } => WireDiffStatus::Removed,
            DiffStatus::Modified { .. } => WireDiffStatus::Modified,
            DiffStatus::TypeChanged { .. } => WireDiffStatus::TypeChanged,
            DiffStatus::SkippedCredential { .. } => WireDiffStatus::SkippedCredential,
            DiffStatus::Unchanged => WireDiffStatus::Unchanged,
        };
        let hunk = if args.stat {
            None
        } else if diff.redacted {
            Some(CLI_REDACTED_MARKER.to_owned())
        } else {
            diff.hunks
        };
        files.push(FileDiffWire {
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

    Ok(CommandOutput::with_warnings(
        DiffData {
            from: from_ref.map(DiffSide::wire_string),
            to: to_ref.wire_string(),
            stat_only: args.stat,
            max_lines: args.max_lines,
            truncated: any_truncated,
            files,
        },
        warnings,
    ))
}

/// Executes `bak restore` (two-phase fail-closed preview -> confirm token -> `pre-restore` -> apply).
///
/// # Errors
///
/// Returns [`CliError`] on missing snapshot, invalid/expired token (`exit 3`), drift conflict (`exit 3`),
/// or atomic write failure.
pub(crate) fn run_restore(
    ctx: &AppContext,
    args: &RestoreArgs,
) -> Result<CommandOutput<RestoreData>, CliError> {
    let config = ctx.load_config_readonly()?;
    let store = ctx.open_store_readonly()?.ok_or_else(|| {
        CliError::env_missing(
            "restore: snapshot store does not exist",
            Some("run `bak snap` first to create a snapshot".to_owned()),
        )
    })?;
    let target_id = resolve_target_snapshot_id(&store, ctx.fs, args.snapshot_id.as_deref())?;
    let path_filter = parse_path_filter(&args.paths)?;
    let now_unix = AppContext::now_unix();

    if args.dry_run || args.confirm_token.is_none() {
        return preview_snapshot_restore(
            ctx,
            &store,
            &config,
            "restore",
            &target_id,
            path_filter.as_deref(),
            now_unix,
        );
    }

    let token_str = args.confirm_token.as_deref().unwrap_or_default();
    apply_snapshot_restore(
        ctx,
        &store,
        &config,
        "restore",
        &target_id,
        path_filter.as_deref(),
        token_str,
        now_unix,
    )
}

/// Executes `bak undo` (shorthand targeting the latest `pre-restore` snapshot).
///
/// # Errors
///
/// Returns [`CliError`] if no `pre-restore` snapshot exists, token expired, or drift occurred.
pub(crate) fn run_undo(
    ctx: &AppContext,
    args: &UndoArgs,
) -> Result<CommandOutput<RestoreData>, CliError> {
    let config = ctx.load_config_readonly()?;
    let store = ctx.open_store_readonly()?.ok_or_else(|| {
        CliError::env_missing(
            "undo: snapshot store does not exist",
            Some("no pre-restore safety snapshot is available".to_owned()),
        )
    })?;
    let now_unix = AppContext::now_unix();
    let target_id = if let Some(ref token_str) = args.confirm_token
        && !args.dry_run
    {
        let record = find_pending_token(&store, ctx.fs, token_str)?
            .filter(|r| r.kind == "undo")
            .ok_or_else(|| {
                CliError::token_expired("undo: confirmation token not found or expired")
            })?;
        SnapshotId::parse(&record.snapshot_id)
            .map_err(|err| CliError::validation(format!("undo snapshot id: {err}")))?
    } else {
        find_latest_pre_restore_id(&store, ctx.fs)?.ok_or_else(|| {
            CliError::env_missing("undo: no pre-restore safety snapshot found", None)
        })?
    };

    if args.dry_run || args.confirm_token.is_none() {
        return preview_snapshot_restore(ctx, &store, &config, "undo", &target_id, None, now_unix);
    }

    let token_str = args.confirm_token.as_deref().unwrap_or_default();
    apply_snapshot_restore(
        ctx, &store, &config, "undo", &target_id, None, token_str, now_unix,
    )
}

/// Executes `bak export` with double-locked credential protection and mandatory encryption.
///
/// # Errors
///
/// Returns [`CliError`] on double-lock failure (`exit 4`), missing encryption (`exit 4`),
/// scanner hits (`exit 4`), or write failure.
#[expect(
    clippy::too_many_lines,
    reason = "export orchestrates double-lock policy, scan, and streaming age sealing"
)]
pub(crate) fn run_export(
    ctx: &AppContext,
    args: &ExportArgs,
) -> Result<CommandOutput<ExportData>, CliError> {
    let config = ctx.load_config_readonly()?;
    if args.passphrase_prompt {
        return Err(CliError::new(
            ErrorCode::UnsupportedOperation,
            "export: interactive passphrase prompt is unavailable without echo-free tty support",
            false,
            Some("use --passphrase-stdin or --recipient <age1pq1...>".to_owned()),
        ));
    }
    validate_export_policy(&config, args)?;

    let store = ctx.ensure_store()?;
    let now_unix = AppContext::now_unix();
    let collected = collect_authored_entries(ctx, &config, None)?;
    let created_id = if collected.entries.is_empty() {
        None
    } else {
        let _lock = acquire_store_lock(&store, ctx.fs)?;
        let inputs = collected
            .entries
            .into_iter()
            .map(crate::collect::CollectedEntry::into_snapshot_input)
            .collect();
        create_snapshot(
            &store,
            &ctx.fs,
            SnapshotRequest {
                reason: SnapshotReason::PreExport,
                label: Some("pre-export"),
                now_unix,
                if_changed: true,
                config: &config,
                entries: inputs,
            },
        )?
        .snapshot_id
    };

    let manifest = match created_id {
        Some(ref id) => store.get_manifest(&ctx.fs, id)?,
        None => store
            .list_manifests(&ctx.fs, 1, None)?
            .manifests
            .into_iter()
            .next()
            .ok_or_else(|| {
                CliError::env_missing(
                    "export: no snapshot available to export",
                    Some("run `bak snap` after adding agent configs".to_owned()),
                )
            })?,
    };

    let scanner = LightweightScanner::new();
    let mut export_entries = Vec::with_capacity(manifest.entries.len());
    let mut scan_hit_count = 0usize;
    let mut total_bytes = 0u64;

    for entry in &manifest.entries {
        let raw_opt = match entry.kind {
            bak_cas::StoredEntryKind::Regular => {
                let digest = entry.digest.ok_or_else(|| {
                    CliError::new(
                        ErrorCode::CasCorrupt,
                        "export: regular manifest entry missing digest",
                        false,
                        None,
                    )
                })?;
                let bytes = Zeroizing::new(store.get_blob_verified(&ctx.fs, &digest)?);
                total_bytes = total_bytes.saturating_add(bytes.len() as u64);
                Some(bytes)
            }
            bak_cas::StoredEntryKind::Symlink => None,
        };
        let sensitivity = scanner.scan_entry(&entry.path, raw_opt.as_deref().map(Vec::as_slice));
        if !matches!(sensitivity, SensitivityClass::Clean) {
            scan_hit_count += 1;
        }
        export_entries.push(ExportEntry {
            path: entry.path.clone(),
            meta: EntryMeta {
                size: entry.size,
                mode: entry.mode,
                mtime_unix: entry.mtime_unix,
                kind: entry.to_entry_kind(),
                digest: entry.digest,
            },
            sensitivity,
        });
    }

    let include_creds = args.include_credentials && args.confirm_credentials;
    if args.plain_dir {
        let proof = CleanScanProof::from_zero_hits(scan_hit_count)
            .map_err(|err| CliError::from(bak_core::CoreError::Export(err)))?;
        let plan =
            ExportPlan::new_excluding_credentials(manifest.snapshot_id.clone(), export_entries);
        let skipped = plan.skipped_credentials().len() as u64;
        let entry_count = if args.dry_run {
            plan.into_plain_dir_plan(proof).len() as u64
        } else {
            std::fs::create_dir_all(&args.out).map_err(|err| {
                CliError::new(
                    ErrorCode::IoError,
                    format!(
                        "export plain dir: create output directory failed ({:?})",
                        err.kind()
                    ),
                    false,
                    None,
                )
            })?;
            let out_root = OsFs::verify_root(&args.out)?;
            export_plain_dir(&store, &ctx.fs, &out_root, plan, proof)? as u64
        };
        return Ok(CommandOutput::new(ExportData {
            mode: "plain-dir",
            snapshot_id: manifest.snapshot_id.as_str().to_owned(),
            dry_run: args.dry_run,
            entry_count,
            plaintext_bytes: total_bytes,
            ciphertext_bytes: None,
            contains_credentials: false,
            skipped_credential_count: skipped,
        }));
    }

    let spec = read_encryption_spec(args)?;
    let base_plan =
        ExportPlan::new_excluding_credentials(manifest.snapshot_id.clone(), export_entries.clone());

    let (entry_count, ciphertext_bytes, contains_credentials, skipped_count) = if args.dry_run {
        let sealed_meta = if include_creds {
            let ack = CredentialExportAck::from_explicit_flags(
                args.include_credentials,
                args.confirm_credentials,
            )
            .map_err(|err| CliError::from(bak_core::CoreError::Export(err)))?;
            base_plan
                .include_credentials(ack, export_entries)
                .seal_with(spec)
                .into_sealed_payload()
        } else {
            base_plan.seal_with(spec).into_sealed_payload()
        };
        (
            sealed_meta.entries.len() as u64,
            None,
            sealed_meta.contains_credentials,
            sealed_meta.skipped_credentials.len() as u64,
        )
    } else {
        let (out_root, out_rel) = verify_file_location(&args.out, true)?;
        let cipher = AgeCipher::new();
        let meta = if include_creds {
            let ack = CredentialExportAck::from_explicit_flags(
                args.include_credentials,
                args.confirm_credentials,
            )
            .map_err(|err| CliError::from(bak_core::CoreError::Export(err)))?;
            let sealed = base_plan
                .include_credentials(ack, export_entries)
                .seal_with(spec);
            export_encrypted_bundle(
                &store,
                &ctx.fs,
                &out_root,
                &out_rel,
                sealed,
                &cipher,
                now_unix,
                DEFAULT_MAX_BUNDLE_BYTES,
            )?
        } else {
            let sealed = base_plan.seal_with(spec);
            export_encrypted_bundle(
                &store,
                &ctx.fs,
                &out_root,
                &out_rel,
                sealed,
                &cipher,
                now_unix,
                DEFAULT_MAX_BUNDLE_BYTES,
            )?
        };
        (
            meta.entry_count as u64,
            Some(meta.ciphertext_bytes),
            meta.contains_credentials,
            meta.skipped_credentials.len() as u64,
        )
    };

    let mut warnings = Vec::new();
    if contains_credentials {
        warnings.push("exported bundle contains credentials (encrypted with age)".to_owned());
    }

    Ok(CommandOutput::with_warnings(
        ExportData {
            mode: "age",
            snapshot_id: manifest.snapshot_id.as_str().to_owned(),
            dry_run: args.dry_run,
            entry_count,
            plaintext_bytes: total_bytes,
            ciphertext_bytes,
            contains_credentials,
            skipped_credential_count: skipped_count,
        },
        warnings,
    ))
}

/// Executes `bak import` in memory (zero plaintext temp files) with two-phase confirmation.
///
/// # Errors
///
/// Returns [`CliError`] on decryption failure, unapproved credentials (`exit 4`),
/// expired/missing token (`exit 3`), drift conflict (`exit 3`), or write failure.
#[expect(
    clippy::too_many_lines,
    reason = "import orchestrates in-memory decryption, preview token, and confirmed apply"
)]
pub(crate) fn run_import(
    ctx: &AppContext,
    args: &ImportArgs,
) -> Result<CommandOutput<RestoreData>, CliError> {
    if args.passphrase_prompt {
        return Err(CliError::new(
            ErrorCode::UnsupportedOperation,
            "import: interactive passphrase prompt is unavailable without echo-free tty support",
            false,
            Some("use --passphrase-stdin or --identity <file>".to_owned()),
        ));
    }
    let spec = read_decryption_spec(args)?;
    let (in_root, in_rel) = verify_file_location(&args.path, false)?;
    let cipher = AgeCipher::new();
    let imported = import_encrypted_bundle(
        &ctx.fs,
        &in_root,
        &in_rel,
        &cipher,
        &spec,
        &ImportLimits::default(),
        args.include_credentials,
    )?;

    let store = ctx.ensure_store()?;
    let now_unix = AppContext::now_unix();
    let mut live_fp_items = Vec::with_capacity(imported.entries.len());
    let mut live_states = Vec::with_capacity(imported.entries.len());
    let mut bundle_fp_items = Vec::with_capacity(imported.entries.len());
    let mut preview_files = Vec::with_capacity(imported.entries.len());

    for staged in &imported.entries {
        let state = read_live_state(ctx, &staged.entry.path)?;
        let action =
            classify_restore_action(&staged.entry.meta.kind, staged.entry.meta.digest, &state);
        live_fp_items.push(live_state_fp_item(&staged.entry.path, &state));
        bundle_fp_items.push((
            staged.entry.path.case_fold_key(),
            staged.entry.meta.kind.clone(),
            staged.entry.meta.digest,
        ));
        let is_credential = !matches!(
            classify_path(&staged.entry.path, &[]),
            SensitivityClass::Clean
        );
        preview_files.push(RestoreFileWire {
            path: staged.entry.path.as_str().to_owned(),
            action,
            is_credential,
        });
        live_states.push((staged.entry.path.clone(), state));
    }

    let live_fp = compute_live_fingerprint(&live_fp_items);
    let bundle_fp = compute_live_fingerprint(&bundle_fp_items);
    let mut warnings = Vec::new();
    if imported.contains_credentials {
        let names: Vec<&str> = imported
            .entries
            .iter()
            .filter(|e| !matches!(classify_path(&e.entry.path, &[]), SensitivityClass::Clean))
            .map(|e| e.entry.path.as_str())
            .collect();
        warnings.push(format!(
            "bundle includes credential files: {}",
            names.join(", ")
        ));
    }

    if args.dry_run || args.confirm_token.is_none() {
        let expires_at_unix = now_unix.saturating_add(RESTORE_TOKEN_TTL_SECONDS);
        let token_digest =
            mint_token_digest(&imported.snapshot_id, now_unix, &live_fp, Some(&bundle_fp));
        let token = RestoreToken::from_digest(&token_digest, expires_at_unix, live_fp);
        let token_str = token.as_str().to_owned();
        let expires_at = format_rfc3339_utc(expires_at_unix)?;

        save_pending_token(
            &store,
            ctx.fs,
            PendingTokenRecord {
                token: token_str.clone(),
                kind: "import".to_owned(),
                snapshot_id: imported.snapshot_id.as_str().to_owned(),
                paths: Vec::new(),
                live_fingerprint_hex: live_fp.to_hex(),
                bundle_fingerprint_hex: Some(bundle_fp.to_hex()),
                created_at_unix: now_unix,
                expires_at_unix,
            },
            now_unix,
        )?;

        let mut env_warnings = warnings.clone();
        env_warnings.push(format!(
            "dry-run only: pass --confirm-token {token_str} to apply import"
        ));
        return Ok(CommandOutput::with_warnings(
            RestoreData {
                phase: WireRestorePhase::Preview,
                target_snapshot_id: imported.snapshot_id.as_str().to_owned(),
                confirm_token: Some(token_str),
                expires_at: Some(expires_at),
                safety_snapshot_id: None,
                restored_count: 0,
                skipped_credential_count: imported.skipped_credentials.len() as u64,
                files: preview_files,
                warnings,
            },
            env_warnings,
        ));
    }

    let provided = args.confirm_token.as_deref().unwrap_or_default();
    let record = find_pending_token(&store, ctx.fs, provided)?
        .filter(|r| r.kind == "import")
        .ok_or_else(|| {
            CliError::token_expired("import: confirmation token not found or expired")
        })?;
    if now_unix >= record.expires_at_unix {
        return Err(CliError::token_expired(
            "import: confirmation token expired",
        ));
    }
    if record.snapshot_id != imported.snapshot_id.as_str()
        || record.bundle_fingerprint_hex.as_deref() != Some(bundle_fp.to_hex().as_str())
    {
        return Err(CliError::token_expired(
            "import: confirmation token does not match bundle contents",
        ));
    }
    let stored_live_fp = parse_digest_hex(&record.live_fingerprint_hex)?;
    if stored_live_fp != live_fp {
        return Err(CliError::drift_conflict(
            "import: live config changed after preview",
        ));
    }

    let _lock = acquire_store_lock(&store, ctx.fs)?;
    let (safety_id, covered_keys, rollback) = capture_safety_snapshot_multi(
        ctx,
        &store,
        live_states,
        now_unix,
        args.include_credentials,
    )?;
    let token = RestoreToken::new(
        provided.strip_prefix("ctok_").unwrap_or_default(),
        record.expires_at_unix,
        stored_live_fp,
    )
    .map_err(|err| CliError::token_expired(err.to_string()))?;

    let confirmed = imported
        .restore_plan
        .mark_previewed(token, stored_live_fp)
        .confirm(
            provided,
            &live_fp,
            now_unix,
            safety_id.clone(),
            &covered_keys,
        )
        .map_err(|err| CliError::from(bak_core::CoreError::Restore(err)))?;
    let (_, targets) = confirmed.into_apply_targets();
    let payloads: Vec<Option<Zeroizing<Vec<u8>>>> =
        imported.entries.into_iter().map(|e| e.payload).collect();
    apply_targets_with_rollback(ctx, &store, &targets, &payloads, &rollback)?;
    consume_pending_token(&store, ctx.fs, provided, now_unix)?;

    Ok(CommandOutput::with_warnings(
        RestoreData {
            phase: WireRestorePhase::Applied,
            target_snapshot_id: imported.snapshot_id.as_str().to_owned(),
            confirm_token: None,
            expires_at: None,
            safety_snapshot_id: Some(safety_id.as_str().to_owned()),
            restored_count: targets.len() as u64,
            skipped_credential_count: imported.skipped_credentials.len() as u64,
            files: preview_files,
            warnings: warnings.clone(),
        },
        warnings,
    ))
}

/// Executes `bak doctor` (strictly read-only — never creates store dirs or mutates v1).
///
/// # Errors
///
/// Returns [`CliError`] only on unexpected internal failures.
#[expect(
    clippy::too_many_lines,
    reason = "doctor runs all read-only health, exclusion, and symlink checks"
)]
pub(crate) fn run_doctor(ctx: &AppContext) -> CommandOutput<DoctorData> {
    let mut checks = Vec::new();
    let mut warnings = Vec::new();

    let (config, config_ok) = match ctx.load_config_readonly() {
        Ok(cfg) => {
            checks.push(DoctorCheckWire {
                id: "config-schema".to_owned(),
                status: WireCheckStatus::Pass,
                message: "bak/v2/config.toml validated cleanly in read-only mode".to_owned(),
                hint: None,
            });
            (cfg, true)
        }
        Err(err) => {
            checks.push(DoctorCheckWire {
                id: "config-schema".to_owned(),
                status: WireCheckStatus::Fail,
                message: err.message,
                hint: Some("fix bak/v2/config.toml syntax or remove unknown fields".to_owned()),
            });
            (AppConfig::default(), false)
        }
    };

    let mode = ctx.store_mode();
    let store_check = if !ctx.paths.store_dir.exists() {
        DoctorCheckWire {
            id: "store-permissions".to_owned(),
            status: WireCheckStatus::Skip,
            message: "snapshot store has not been initialized yet".to_owned(),
            hint: Some("run `bak snap` to create the private snapshot store".to_owned()),
        }
    } else if mode == "0700" || mode == "user-sid-dacl" {
        DoctorCheckWire {
            id: "store-permissions".to_owned(),
            status: WireCheckStatus::Pass,
            message: format!("snapshot store directory permissions are restricted ({mode})"),
            hint: None,
        }
    } else {
        let msg = format!("snapshot store directory mode is {mode} (expected 0700)");
        warnings.push(msg.clone());
        DoctorCheckWire {
            id: "store-permissions".to_owned(),
            status: WireCheckStatus::Warn,
            message: msg,
            hint: Some("run `chmod 700` on the snapshot store directory".to_owned()),
        }
    };
    checks.push(store_check);

    let sched = inspect_scheduler_wire(ctx, &mut warnings);
    checks.push(if !sched.installed {
        DoctorCheckWire {
            id: "scheduler-heartbeat".to_owned(),
            status: WireCheckStatus::Skip,
            message: "native background scheduler is not installed".to_owned(),
            hint: Some(
                "run `bak schedule install --interval 15m` to enable automatic snapshots"
                    .to_owned(),
            ),
        }
    } else if sched.stale {
        DoctorCheckWire {
            id: "scheduler-heartbeat".to_owned(),
            status: WireCheckStatus::Warn,
            message: "native scheduler heartbeat is overdue".to_owned(),
            hint: Some("check `bak schedule status` or run `bak snap`".to_owned()),
        }
    } else {
        DoctorCheckWire {
            id: "scheduler-heartbeat".to_owned(),
            status: WireCheckStatus::Pass,
            message: "native scheduler is installed and healthy".to_owned(),
            hint: None,
        }
    });

    let detected_agents = detect_tracked_agents(&ctx.paths);
    checks.push(DoctorCheckWire {
        id: "detected-agents".to_owned(),
        status: WireCheckStatus::Pass,
        message: if detected_agents.is_empty() {
            "no supported agent harness directories detected yet".to_owned()
        } else {
            format!(
                "detected {} agent harness(es): {}",
                detected_agents.len(),
                detected_agents.join(", ")
            )
        },
        hint: None,
    });

    let enabled_at = AppContext::format_enabled_at(&config);
    if config.include_credentials {
        let msg = format!(
            "credentials: INCLUDED (since {})",
            enabled_at.as_deref().unwrap_or("unknown")
        );
        warnings.push(msg.clone());
        checks.push(DoctorCheckWire {
            id: "credential-policy".to_owned(),
            status: WireCheckStatus::Warn,
            message: msg,
            hint: Some("exports still require --include-credentials, --confirm-credentials, and age encryption".to_owned()),
        });
    } else {
        checks.push(DoctorCheckWire {
            id: "credential-policy".to_owned(),
            status: WireCheckStatus::Pass,
            message: "credentials: excluded (default)".to_owned(),
            hint: None,
        });
    }

    let v1_detected = ctx.paths.v1_legacy_config_hint.exists();
    if v1_detected {
        warnings.push("legacy bak v1 config detected; left untouched".to_owned());
        checks.push(DoctorCheckWire {
            id: "legacy-v1-config".to_owned(),
            status: WireCheckStatus::Warn,
            message: "legacy bak v1 config detected and left untouched in read-only mode"
                .to_owned(),
            hint: Some(
                "v2 reads bak/v2/config.toml exclusively and never migrates v1 files".to_owned(),
            ),
        });
    }

    let symlink_report = scan_symlinks_readonly(&ctx.paths);
    if !symlink_report.broken_symlinks.is_empty() {
        let msg = format!(
            "{} broken symlink(s) detected",
            symlink_report.broken_symlinks.len()
        );
        warnings.push(msg.clone());
        checks.push(DoctorCheckWire {
            id: "broken-symlinks".to_owned(),
            status: WireCheckStatus::Warn,
            message: msg,
            hint: Some(
                "remove or repair the dangling link in the listed harness directory".to_owned(),
            ),
        });
    }

    let omarchy_exclusions = OmarchyExclusionsWire {
        detected: symlink_report.omarchy_detected,
        skipped_symlink_count: symlink_report.omarchy_skipped_count,
        account_store_excluded: true,
        rules: vec![
            "/usr/share/omarchy/default/agents/skills/*".to_owned(),
            ".local/state/omarchy/agent-accounts/**".to_owned(),
            ".local/state/omarchy/agents/accounts/**".to_owned(),
            ".config/omarchy/credentials/**".to_owned(),
        ],
    };

    let healthy = config_ok
        && checks
            .iter()
            .all(|check| !matches!(check.status, WireCheckStatus::Fail));

    CommandOutput::with_warnings(
        DoctorData {
            healthy,
            checks,
            v1_detected_read_only: v1_detected,
            omarchy_exclusions,
            broken_symlinks: symlink_report.broken_symlinks,
            include_credentials: config.include_credentials,
            include_credentials_enabled_at: enabled_at,
        },
        warnings,
    )
}

/// Executes `bak schedule <install|remove|status>`.
///
/// # Errors
///
/// Returns [`CliError`] on invalid profile slug (`exit 2`) or unavailable scheduler (`exit 5`).
pub(crate) fn run_schedule(
    ctx: &AppContext,
    command: &ScheduleCommand,
) -> Result<CommandOutput<ScheduleData>, CliError> {
    let backend = ctx.scheduler_backend();
    let scheduler = NativeScheduler::for_paths(&ctx.paths);

    match command {
        ScheduleCommand::Install {
            interval, profile, ..
        } => {
            let slug = bak_core::ProfileSlug::parse(profile)
                .map_err(|err| CliError::validation(format!("schedule profile: {err}")))?;
            let (sched_interval, interval_secs) = map_interval(*interval);
            let exe_path = std::env::current_exe().map_err(|err| {
                CliError::env_missing(
                    format!(
                        "schedule install: resolve current executable failed ({:?})",
                        err.kind()
                    ),
                    None,
                )
            })?;
            let exe_str = exe_path.to_str().ok_or_else(|| {
                CliError::validation("schedule install: executable path is not valid utf-8")
            })?;
            scheduler
                .install(&slug, sched_interval, exe_str)
                .map_err(|err| CliError::from(bak_core::CoreError::Scheduler(err)))?;
            let _ = ctx.write_scheduler_meta(&SchedulerMeta {
                interval_seconds: Some(interval_secs),
                last_run_unix: None,
            });
            Ok(CommandOutput::new(ScheduleData {
                action: "install",
                profile: slug.as_str().to_owned(),
                backend,
                installed: true,
                enabled: Some(true),
                interval_seconds: Some(interval_secs),
            }))
        }
        ScheduleCommand::Remove { profile, .. } => {
            let slug = bak_core::ProfileSlug::parse(profile)
                .map_err(|err| CliError::validation(format!("schedule profile: {err}")))?;
            scheduler
                .remove(&slug)
                .map_err(|err| CliError::from(bak_core::CoreError::Scheduler(err)))?;
            Ok(CommandOutput::new(ScheduleData {
                action: "remove",
                profile: slug.as_str().to_owned(),
                backend,
                installed: false,
                enabled: Some(false),
                interval_seconds: None,
            }))
        }
        ScheduleCommand::Status { profile, .. } => {
            let slug = bak_core::ProfileSlug::parse(profile)
                .map_err(|err| CliError::validation(format!("schedule profile: {err}")))?;
            let status = scheduler
                .status(&slug)
                .map_err(|err| CliError::from(bak_core::CoreError::Scheduler(err)))?;
            let meta = ctx.read_scheduler_meta();
            let (installed, enabled, interval_seconds) = match status {
                ScheduleStatus::Installed { enabled, interval } => (
                    true,
                    Some(enabled),
                    interval
                        .map(interval_to_seconds)
                        .or_else(|| meta.and_then(|m| m.interval_seconds)),
                ),
                ScheduleStatus::NotInstalled => (false, Some(false), None),
                ScheduleStatus::Unknown => (false, None, None),
            };
            Ok(CommandOutput::new(ScheduleData {
                action: "status",
                profile: slug.as_str().to_owned(),
                backend,
                installed,
                enabled,
                interval_seconds,
            }))
        }
    }
}

/// Executes the ultra-fast synchronous `bak hook pre-edit` / `post-edit` event handler.
///
/// Reads at most 256 KiB from stdin and rejects non-config paths strictly in memory
/// with zero lock acquisition or CAS I/O.
///
/// Returns `(HookDecision, exit_code)`.
#[must_use]
pub(crate) fn run_hook_event(ctx: &AppContext, args: &HookEventArgs) -> (HookDecision, u8) {
    let mut raw = Vec::new();
    let cap = (MAX_HOOK_STDIN_BYTES as u64) + 1;
    if io::stdin().lock().take(cap).read_to_end(&mut raw).is_err() {
        return hook_error_response(args.fail_closed, "failed reading hook payload on stdin");
    }
    if raw.len() > MAX_HOOK_STDIN_BYTES {
        return hook_error_response(args.fail_closed, "hook stdin payload exceeds 256 KiB cap");
    }
    if raw.is_empty() || raw.iter().all(u8::is_ascii_whitespace) {
        return (allow_decision(), 0);
    }

    let candidates = extract_hook_candidates(&raw);
    let matched = candidates.iter().find_map(|candidate| {
        match_watched_hook_path(&ctx.paths, candidate).map(|agent| (agent, candidate.as_str()))
    });
    let Some((agent, matched_path)) = matched else {
        return (allow_decision(), 0);
    };

    let target_agent = args.agent.map_or(agent, hook_agent_id);
    if let Err(err) = try_hook_snapshot(ctx, target_agent, matched_path) {
        if matches!(err.code, ErrorCode::LockBusy) {
            tracing::warn!("bak hook skipped snapshot because store lock is busy");
            return (allow_decision(), 0);
        }
        return hook_error_response(args.fail_closed, &err.message);
    }

    (allow_decision(), 0)
}

/// Executes `bak hook install` or `bak hook status`.
///
/// # Errors
///
/// Returns [`CliError`] if config loading fails.
pub(crate) fn run_hook_info(
    ctx: &AppContext,
    command: &HookCommand,
) -> Result<CommandOutput<HookInfoData>, CliError> {
    let config = ctx.load_config_readonly()?;
    match command {
        HookCommand::Install { agent, .. } => {
            let agents: &[HookAgentArg] = match agent {
                Some(single) => std::slice::from_ref(single),
                None => &[
                    HookAgentArg::Claude,
                    HookAgentArg::Opencode,
                    HookAgentArg::Codex,
                    HookAgentArg::Gemini,
                ],
            };
            let snippets = agents.iter().copied().map(build_hook_snippet).collect();
            Ok(CommandOutput::new(HookInfoData {
                action: "install",
                debounce_seconds: config.debounce_seconds,
                volatile_debounce_seconds: config.volatile_debounce_seconds,
                snippets,
            }))
        }
        HookCommand::Status { .. } => Ok(CommandOutput::new(HookInfoData {
            action: "status",
            debounce_seconds: config.debounce_seconds,
            volatile_debounce_seconds: config.volatile_debounce_seconds,
            snippets: Vec::new(),
        })),
        HookCommand::PreEdit(_) | HookCommand::PostEdit(_) => Err(CliError::validation(
            "hook info: invalid subcommand dispatch",
        )),
    }
}

/// Executes `bak config <show|get|set>`.
///
/// # Errors
///
/// Returns [`CliError`] on unknown key, invalid value (`exit 2`), or config write failure.
pub(crate) fn run_config(
    ctx: &AppContext,
    command: &ConfigCommand,
) -> Result<CommandOutput<ConfigData>, CliError> {
    let mut config = ctx.load_config_readonly()?;
    match command {
        ConfigCommand::Show { .. } => {
            let warnings = AppContext::credential_warning(&config)
                .into_iter()
                .collect();
            Ok(CommandOutput::with_warnings(
                config_to_wire("show", &config, None, None),
                warnings,
            ))
        }
        ConfigCommand::Get { key, .. } => {
            let value = get_config_value(&config, key)?;
            Ok(CommandOutput::new(config_to_wire(
                "get",
                &config,
                Some(key.clone()),
                Some(value),
            )))
        }
        ConfigCommand::Set { key, value, .. } => {
            apply_config_set(&mut config, key, value, AppContext::now_unix())?;
            ctx.save_config(&config)?;
            let warnings = if key == "include_credentials" && config.include_credentials {
                AppContext::credential_warning(&config)
                    .into_iter()
                    .collect()
            } else {
                Vec::new()
            };
            let normalized = get_config_value(&config, key)?;
            Ok(CommandOutput::with_warnings(
                config_to_wire("set", &config, Some(key.clone()), Some(normalized)),
                warnings,
            ))
        }
    }
}

fn try_hook_snapshot(ctx: &AppContext, _agent: &str, matched_path: &str) -> Result<(), CliError> {
    let config = ctx.load_config_readonly()?;
    let store = ctx.ensure_store()?;
    let _lock = acquire_store_lock(&store, ctx.fs)?;
    let now_unix = AppContext::now_unix();
    let debounce_state = store.read_debounce_state(&ctx.fs)?;
    let is_claude_state = matched_path.replace('\\', "/").ends_with(".claude.json");
    if is_claude_state {
        let rel = CanonicalRelPath::parse(".claude.json")
            .map_err(|err| CliError::validation(format!("hook path: {err}")))?;
        let last = debounce_state.get(rel.case_fold_key().as_str()).copied();
        if bak_cas::check_debounce(&rel, last, now_unix, &config).is_debounced() {
            return Ok(());
        }
    }
    // Capture a full baseline across all tracked harnesses so `bak status` never sees partial drift.
    let collected = collect_authored_entries(ctx, &config, None)?;
    if collected.entries.is_empty() {
        return Ok(());
    }
    let inputs = collected
        .entries
        .into_iter()
        .map(crate::collect::CollectedEntry::into_snapshot_input)
        .collect();
    let _ = create_snapshot(
        &store,
        &ctx.fs,
        SnapshotRequest {
            reason: SnapshotReason::Hook,
            label: None,
            now_unix,
            if_changed: true,
            config: &config,
            entries: inputs,
        },
    )?;
    Ok(())
}

fn extract_hook_candidates(raw: &[u8]) -> Vec<String> {
    let Ok(json): Result<Value, _> = serde_json::from_slice(raw) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for ptr in ["/tool_input/file_path", "/tool_input/path", "/path"] {
        if let Some(s) = json.pointer(ptr).and_then(Value::as_str) {
            out.push(s.to_owned());
        }
    }
    if let Some(arr) = json.pointer("/tool_input/paths").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                out.push(s.to_owned());
            }
        }
    }
    for ptr in ["/tool_input/command", "/command"] {
        if let Some(cmd) = json.pointer(ptr).and_then(Value::as_str) {
            for token in
                cmd.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '=' | ';'))
            {
                if !token.is_empty() {
                    out.push(token.to_owned());
                }
            }
        }
    }
    out
}

const fn allow_decision() -> HookDecision {
    HookDecision {
        decision: "allow",
        reason: None,
    }
}

fn hook_error_response(fail_closed: bool, message: &str) -> (HookDecision, u8) {
    if fail_closed {
        (
            HookDecision {
                decision: "block",
                reason: Some(format!("bak pre-edit snapshot failed: {message}")),
            },
            2,
        )
    } else {
        tracing::warn!("bak hook snapshot skipped after error: {message}");
        (allow_decision(), 0)
    }
}

fn build_hook_snippet(agent: HookAgentArg) -> HookSnippetWire {
    let id = hook_agent_id(agent);
    let snippet = match agent {
        HookAgentArg::Claude => {
            r#"{"hooks":{"PreToolUse":[{"matcher":"Write|Edit|MultiEdit|Bash","hooks":[{"type":"command","command":"bak hook pre-edit --agent claude"}]}]}}"#
                .to_owned()
        }
        HookAgentArg::Opencode => {
            r#"{"plugin":"bak-hook","event":"tool.execute.before","command":"bak hook pre-edit --agent opencode"}"#
                .to_owned()
        }
        HookAgentArg::Codex => {
            r#"{"hooks":{"PreToolUse":[{"matcher":"apply_patch|shell","hooks":[{"type":"command","command":"bak hook pre-edit --agent codex"}]}]}}"#
                .to_owned()
        }
        HookAgentArg::Gemini => {
            r#"{"hooks":{"BeforeTool":[{"matcher":"write_file|replace|run_shell_command","hooks":[{"type":"command","command":"bak hook pre-edit --agent gemini"}]}]}}"#
                .to_owned()
        }
    };
    HookSnippetWire { agent: id, snippet }
}

const fn hook_agent_id(agent: HookAgentArg) -> &'static str {
    match agent {
        HookAgentArg::Claude => "claude",
        HookAgentArg::Opencode => "opencode",
        HookAgentArg::Codex => "codex",
        HookAgentArg::Gemini => "gemini",
    }
}

fn validate_export_policy(config: &AppConfig, args: &ExportArgs) -> Result<(), CliError> {
    if args.plain_dir {
        if config.include_credentials {
            return Err(CliError::encryption_required(
                "export plain dir: forbidden while include_credentials is enabled in config",
                Some("export encrypted with --recipient or --passphrase-stdin, or disable include_credentials".to_owned()),
            ));
        }
        if args.include_credentials || args.confirm_credentials {
            return Err(CliError::encryption_required(
                "export plain dir: credentials require age encryption",
                Some(
                    "replace --plain-dir with --recipient <age1pq1...> or --passphrase-stdin"
                        .to_owned(),
                ),
            ));
        }
        if args.recipient.is_some() || args.passphrase_stdin {
            return Err(CliError::validation(
                "export: --plain-dir cannot be combined with encryption flags",
            ));
        }
        return Ok(());
    }

    if args.recipient.is_some() && args.passphrase_stdin {
        return Err(CliError::validation(
            "export: specify only one of --recipient or --passphrase-stdin",
        ));
    }
    if args.recipient.is_none() && !args.passphrase_stdin {
        return Err(CliError::encryption_required(
            "export: age encryption is required unless --plain-dir is used on a clean store",
            Some("pass --recipient <age1pq1...> or --passphrase-stdin".to_owned()),
        ));
    }
    if args.include_credentials != args.confirm_credentials {
        return Err(CliError::credential_blocked(
            "export credentials: both --include-credentials and --confirm-credentials are required",
            Some("pass both flags explicitly with age encryption".to_owned()),
        ));
    }
    if config.include_credentials && !args.include_credentials {
        return Err(CliError::credential_blocked(
            "export credentials: include_credentials is enabled in config; pass --include-credentials and --confirm-credentials explicitly",
            Some("pass --include-credentials --confirm-credentials with age encryption, or disable include_credentials".to_owned()),
        ));
    }
    Ok(())
}

fn read_encryption_spec(args: &ExportArgs) -> Result<EncryptionSpec, CliError> {
    if let Some(ref recipient) = args.recipient {
        return Ok(EncryptionSpec::Recipient(recipient.trim().to_owned()));
    }
    if args.passphrase_stdin {
        let pass = read_passphrase_stdin()?;
        return Ok(EncryptionSpec::Passphrase(pass));
    }
    Err(CliError::encryption_required(
        "export: missing encryption method",
        Some("pass --recipient <age1pq1...> or --passphrase-stdin".to_owned()),
    ))
}

fn read_decryption_spec(args: &ImportArgs) -> Result<DecryptionSpec, CliError> {
    if args.identity.is_some() && args.passphrase_stdin {
        return Err(CliError::validation(
            "import: specify only one of --identity or --passphrase-stdin",
        ));
    }
    if let Some(ref identity_path) = args.identity {
        let (root, rel) = verify_file_location(identity_path, false)?;
        let bytes = ctx_read_secret_file(&root, &rel)?;
        return Ok(DecryptionSpec::Identity(bytes));
    }
    if args.passphrase_stdin {
        let pass = read_passphrase_stdin()?;
        return Ok(DecryptionSpec::Passphrase(pass));
    }
    Err(CliError::validation(
        "import: specify --identity <file> or --passphrase-stdin",
    ))
}

fn ctx_read_secret_file(
    root: &bak_core::VerifiedRoot,
    rel: &CanonicalRelPath,
) -> Result<SecretBytes, CliError> {
    let fs = OsFs::new();
    let bytes = fs.read_file(root, rel)?;
    Ok(SecretBytes::new(bytes))
}

fn read_passphrase_stdin() -> Result<SecretBytes, CliError> {
    let mut buf = Zeroizing::new(Vec::new());
    let cap = (MAX_PASSPHRASE_BYTES as u64) + 1;
    io::stdin()
        .lock()
        .take(cap)
        .read_to_end(&mut buf)
        .map_err(|err| {
            CliError::new(
                ErrorCode::IoError,
                format!("read passphrase from stdin failed ({:?})", err.kind()),
                false,
                None,
            )
        })?;
    if buf.len() > MAX_PASSPHRASE_BYTES {
        return Err(CliError::validation("passphrase exceeds 4096-byte limit"));
    }
    if buf.ends_with(b"\n") {
        buf.pop();
        if buf.ends_with(b"\r") {
            buf.pop();
        }
    }
    if buf.is_empty() {
        return Err(CliError::validation("passphrase must not be empty"));
    }
    Ok(SecretBytes::new(buf.to_vec()))
}

fn verify_file_location(
    path: &Path,
    create_parent: bool,
) -> Result<(bak_core::VerifiedRoot, CanonicalRelPath), CliError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if create_parent && !parent.exists() {
        std::fs::create_dir_all(parent).map_err(|err| {
            CliError::new(
                ErrorCode::IoError,
                format!("create parent directory failed ({:?})", err.kind()),
                false,
                None,
            )
        })?;
    }
    let root = OsFs::verify_root(parent)?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| CliError::validation("file path must end in a valid utf-8 file name"))?;
    let rel = CanonicalRelPath::parse(name)
        .map_err(|err| CliError::validation(format!("file name: {err}")))?;
    Ok((root, rel))
}

#[expect(
    clippy::too_many_lines,
    reason = "restore preview verifies blobs, checks policy, and persists preview token"
)]
fn preview_snapshot_restore(
    ctx: &AppContext,
    store: &FlatCasStore,
    config: &AppConfig,
    command_kind: &'static str,
    target_id: &SnapshotId,
    path_filter: Option<&[CanonicalRelPath]>,
    now_unix: i64,
) -> Result<CommandOutput<RestoreData>, CliError> {
    let manifest = store.get_manifest(&ctx.fs, target_id)?;
    let filter_keys: Option<BTreeSet<CaseFoldKey>> =
        path_filter.map(|paths| paths.iter().map(CanonicalRelPath::case_fold_key).collect());

    let mut targets = Vec::new();
    let mut files = Vec::new();
    let mut live_fp_items = Vec::new();
    let mut skipped_credential_count = 0u64;
    let mut warnings = Vec::new();

    for entry in &manifest.entries {
        if let Some(ref keys) = filter_keys
            && !keys.contains(&entry.path.case_fold_key())
        {
            continue;
        }
        match bak_core::should_skip_snapshot(&entry.path, config.include_credentials) {
            bak_core::SkipDecision::SkipAlwaysExcluded { .. } => {
                warnings.push(format!(
                    "skipped always-excluded entry {}",
                    entry.path.as_str()
                ));
                continue;
            }
            bak_core::SkipDecision::SkipCredential { .. } => {
                skipped_credential_count += 1;
                files.push(RestoreFileWire {
                    path: entry.path.as_str().to_owned(),
                    action: WireRestoreAction::SkipCredential,
                    is_credential: true,
                });
                continue;
            }
            bak_core::SkipDecision::Include => {}
        }

        if entry.kind == bak_cas::StoredEntryKind::Regular {
            let digest = entry.digest.ok_or_else(|| {
                CliError::new(
                    ErrorCode::CasCorrupt,
                    "restore preview: regular entry missing digest",
                    false,
                    None,
                )
            })?;
            let _verified = Zeroizing::new(store.get_blob_verified(&ctx.fs, &digest)?);
        }

        let state = read_live_state(ctx, &entry.path)?;
        let kind = entry.to_entry_kind();
        let action = classify_restore_action(&kind, entry.digest, &state);
        live_fp_items.push(live_state_fp_item(&entry.path, &state));
        let is_credential = !matches!(classify_path(&entry.path, &[]), SensitivityClass::Clean);
        files.push(RestoreFileWire {
            path: entry.path.as_str().to_owned(),
            action,
            is_credential,
        });
        targets.push(RestoreTarget {
            path: entry.path.clone(),
            kind,
            digest: entry.digest,
            mode: entry.mode,
        });
    }

    if skipped_credential_count > 0 {
        warnings.push(format!(
            "{skipped_credential_count} credential-flagged file(s) skipped because include_credentials is false"
        ));
    }

    let planned = RestorePlan::new(target_id.clone(), targets)
        .map_err(|err| CliError::from(bak_core::CoreError::Restore(err)))?;
    let live_fp = compute_live_fingerprint(&live_fp_items);
    let expires_at_unix = now_unix.saturating_add(RESTORE_TOKEN_TTL_SECONDS);
    let token_digest = mint_token_digest(target_id, now_unix, &live_fp, None);
    let token = RestoreToken::from_digest(&token_digest, expires_at_unix, live_fp);
    let token_str = token.as_str().to_owned();
    let expires_at = format_rfc3339_utc(expires_at_unix)?;
    let _dry_run = planned.mark_previewed(token, live_fp);

    let stored_paths: Vec<String> = path_filter.map_or_else(Vec::new, |ps| {
        ps.iter().map(|p| p.as_str().to_owned()).collect()
    });
    save_pending_token(
        store,
        ctx.fs,
        PendingTokenRecord {
            token: token_str.clone(),
            kind: command_kind.to_owned(),
            snapshot_id: target_id.as_str().to_owned(),
            paths: stored_paths,
            live_fingerprint_hex: live_fp.to_hex(),
            bundle_fingerprint_hex: None,
            created_at_unix: now_unix,
            expires_at_unix,
        },
        now_unix,
    )?;

    let mut env_warnings = warnings.clone();
    env_warnings.push(format!(
        "dry-run only: pass --confirm-token {token_str} to apply {command_kind}"
    ));

    Ok(CommandOutput::with_warnings(
        RestoreData {
            phase: WireRestorePhase::Preview,
            target_snapshot_id: target_id.as_str().to_owned(),
            confirm_token: Some(token_str),
            expires_at: Some(expires_at),
            safety_snapshot_id: None,
            restored_count: 0,
            skipped_credential_count,
            files,
            warnings,
        },
        env_warnings,
    ))
}

#[expect(
    clippy::too_many_lines,
    reason = "restore apply verifies token, drift, safety snapshot, and rollback"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "restore apply threads explicit store, policy, command kind, target id, filter, token, and clock"
)]
fn apply_snapshot_restore(
    ctx: &AppContext,
    store: &FlatCasStore,
    config: &AppConfig,
    command_kind: &'static str,
    target_id: &SnapshotId,
    path_filter: Option<&[CanonicalRelPath]>,
    provided_token: &str,
    now_unix: i64,
) -> Result<CommandOutput<RestoreData>, CliError> {
    let record = find_pending_token(store, ctx.fs, provided_token)?
        .filter(|r| r.kind == command_kind)
        .ok_or_else(|| {
            CliError::token_expired(format!(
                "{command_kind}: confirmation token not found or expired"
            ))
        })?;
    if now_unix >= record.expires_at_unix {
        return Err(CliError::token_expired(format!(
            "{command_kind}: confirmation token has expired"
        )));
    }
    if record.snapshot_id != target_id.as_str() {
        return Err(CliError::token_expired(format!(
            "{command_kind}: confirmation token belongs to a different snapshot"
        )));
    }
    let filter_keys: Option<BTreeSet<CaseFoldKey>> = match path_filter {
        Some(paths) => Some(paths.iter().map(CanonicalRelPath::case_fold_key).collect()),
        None if !record.paths.is_empty() => Some(
            record
                .paths
                .iter()
                .filter_map(|raw| CanonicalRelPath::parse(raw).ok().map(|p| p.case_fold_key()))
                .collect(),
        ),
        None => None,
    };

    let manifest = store.get_manifest(&ctx.fs, target_id)?;
    let mut targets = Vec::new();
    let mut files = Vec::new();
    let mut live_states = Vec::new();
    let mut live_fp_items = Vec::new();
    let mut skipped_credential_count = 0u64;
    let mut warnings = Vec::new();

    for entry in &manifest.entries {
        if let Some(ref keys) = filter_keys
            && !keys.contains(&entry.path.case_fold_key())
        {
            continue;
        }
        match bak_core::should_skip_snapshot(&entry.path, config.include_credentials) {
            bak_core::SkipDecision::SkipAlwaysExcluded { .. } => continue,
            bak_core::SkipDecision::SkipCredential { .. } => {
                skipped_credential_count += 1;
                files.push(RestoreFileWire {
                    path: entry.path.as_str().to_owned(),
                    action: WireRestoreAction::SkipCredential,
                    is_credential: true,
                });
                continue;
            }
            bak_core::SkipDecision::Include => {}
        }
        let state = read_live_state(ctx, &entry.path)?;
        let kind = entry.to_entry_kind();
        let action = classify_restore_action(&kind, entry.digest, &state);
        live_fp_items.push(live_state_fp_item(&entry.path, &state));
        let is_credential = !matches!(classify_path(&entry.path, &[]), SensitivityClass::Clean);
        files.push(RestoreFileWire {
            path: entry.path.as_str().to_owned(),
            action,
            is_credential,
        });
        live_states.push((entry.path.clone(), state));
        targets.push(RestoreTarget {
            path: entry.path.clone(),
            kind,
            digest: entry.digest,
            mode: entry.mode,
        });
    }

    let stored_fp = parse_digest_hex(&record.live_fingerprint_hex)?;
    let current_fp = compute_live_fingerprint(&live_fp_items);
    if current_fp != stored_fp {
        return Err(CliError::drift_conflict(
            "live config changed after restore preview",
        ));
    }

    let mut payloads = Vec::with_capacity(targets.len());
    for target in &targets {
        match target.kind {
            EntryKind::Regular => {
                let digest = target.digest.ok_or_else(|| {
                    CliError::new(
                        ErrorCode::CasCorrupt,
                        "restore apply: regular target missing digest",
                        false,
                        None,
                    )
                })?;
                payloads.push(Some(Zeroizing::new(
                    store.get_blob_verified(&ctx.fs, &digest)?,
                )));
            }
            EntryKind::Symlink { .. } => payloads.push(None),
        }
    }

    let _lock = acquire_store_lock(store, ctx.fs)?;
    let (safety_id, covered_keys, rollback) = capture_safety_snapshot_multi(
        ctx,
        store,
        live_states,
        now_unix,
        config.include_credentials,
    )?;

    let hash16 = provided_token.strip_prefix("ctok_").unwrap_or_default();
    let token = RestoreToken::new(hash16, record.expires_at_unix, stored_fp)
        .map_err(|err| CliError::token_expired(err.to_string()))?;
    let confirmed = RestorePlan::new(target_id.clone(), targets)
        .map_err(|err| CliError::from(bak_core::CoreError::Restore(err)))?
        .mark_previewed(token, stored_fp)
        .confirm(
            provided_token,
            &current_fp,
            now_unix,
            safety_id.clone(),
            &covered_keys,
        )
        .map_err(|err| CliError::from(bak_core::CoreError::Restore(err)))?;
    let (_, apply_targets) = confirmed.into_apply_targets();
    let (applied_count, skipped_symlink_warnings) =
        apply_targets_with_rollback(ctx, store, &apply_targets, &payloads, &rollback)?;
    consume_pending_token(store, ctx.fs, provided_token, now_unix)?;
    warnings.extend(skipped_symlink_warnings);

    if skipped_credential_count > 0 {
        warnings.push(format!(
            "{skipped_credential_count} credential-flagged file(s) skipped because include_credentials is false"
        ));
    }

    Ok(CommandOutput::with_warnings(
        RestoreData {
            phase: WireRestorePhase::Applied,
            target_snapshot_id: target_id.as_str().to_owned(),
            confirm_token: None,
            expires_at: None,
            safety_snapshot_id: Some(safety_id.as_str().to_owned()),
            restored_count: applied_count as u64,
            skipped_credential_count,
            files,
            warnings: warnings.clone(),
        },
        warnings,
    ))
}

enum RollbackEntry {
    Remove(CanonicalRelPath),
    Regular {
        path: CanonicalRelPath,
        digest: BlobDigest,
        mode: u32,
    },
    Symlink {
        path: CanonicalRelPath,
        target: String,
    },
}

fn capture_safety_snapshot_multi(
    ctx: &AppContext,
    store: &FlatCasStore,
    live_states: Vec<(CanonicalRelPath, LiveState)>,
    now_unix: i64,
    include_credentials: bool,
) -> Result<(SnapshotId, Vec<CaseFoldKey>, Vec<RollbackEntry>), CliError> {
    let mut safety_inputs = Vec::new();
    let mut covered_keys = Vec::with_capacity(live_states.len());
    let mut rollback = Vec::with_capacity(live_states.len());

    for (path, state) in live_states {
        covered_keys.push(path.case_fold_key());
        match state {
            LiveState::Absent => rollback.push(RollbackEntry::Remove(path)),
            LiveState::Regular {
                bytes,
                mode,
                mtime_unix,
            } => {
                let digest = sha256_bytes(&bytes);
                safety_inputs.push(SnapshotInputEntry {
                    path: path.clone(),
                    kind: EntryKind::Regular,
                    mode,
                    mtime_unix,
                    bytes: Some(bytes.to_vec()),
                });
                rollback.push(RollbackEntry::Regular { path, digest, mode });
            }
            LiveState::Symlink {
                target,
                mode,
                mtime_unix,
            } => {
                safety_inputs.push(SnapshotInputEntry {
                    path: path.clone(),
                    kind: EntryKind::Symlink {
                        target: target.clone(),
                    },
                    mode,
                    mtime_unix,
                    bytes: None,
                });
                rollback.push(RollbackEntry::Symlink { path, target });
            }
        }
    }

    let safety_cfg = AppConfig {
        include_credentials,
        ..AppConfig::default()
    };
    let outcome = create_snapshot(
        store,
        &ctx.fs,
        SnapshotRequest {
            reason: SnapshotReason::PreRestore,
            label: Some("pre-restore"),
            now_unix,
            if_changed: false,
            config: &safety_cfg,
            entries: safety_inputs,
        },
    )?;
    let safety_id = outcome.snapshot_id.ok_or_else(|| {
        CliError::new(
            ErrorCode::IoError,
            "capture pre-restore safety snapshot did not yield an id",
            false,
            None,
        )
    })?;
    Ok((safety_id, covered_keys, rollback))
}

fn apply_targets_with_rollback(
    ctx: &AppContext,
    store: &FlatCasStore,
    targets: &[RestoreTarget],
    payloads: &[Option<Zeroizing<Vec<u8>>>],
    rollback: &[RollbackEntry],
) -> Result<(usize, Vec<String>), CliError> {
    let mut touched = Vec::with_capacity(targets.len());
    let mut applied_count = 0usize;
    let mut skipped_warnings = Vec::new();
    for (idx, (target, payload)) in targets.iter().zip(payloads.iter()).enumerate() {
        if let EntryKind::Symlink { target: link } = &target.kind {
            let is_safe = resolve_live_location(&ctx.paths, &target.path)
                .is_some_and(|loc| validate_relative_symlink_target(&loc.rel_path, link).is_ok());
            if !is_safe {
                skipped_warnings.push(format!(
                    "skipped symlink '{}' with non-relative or root-escaping target (existing entry preserved)",
                    target.path.as_str()
                ));
                continue;
            }
        }
        let res = match &target.kind {
            EntryKind::Regular => {
                let bytes = payload.as_deref().map_or(&[][..], Vec::as_slice);
                write_live_regular(ctx, &target.path, bytes, target.mode)
            }
            EntryKind::Symlink { target: link } => write_live_symlink(ctx, &target.path, link),
        };
        if let Err(write_err) = res {
            for &prev_idx in touched.iter().rev() {
                match &rollback[prev_idx] {
                    RollbackEntry::Remove(path) => {
                        let _ = remove_live_entry(ctx, path);
                    }
                    RollbackEntry::Regular { path, digest, mode } => {
                        if let Ok(raw) = store.get_blob_verified(&ctx.fs, digest) {
                            let _ = write_live_regular(ctx, path, &raw, *mode);
                        }
                    }
                    RollbackEntry::Symlink { path, target: link } => {
                        let _ = write_live_symlink(ctx, path, link);
                    }
                }
            }
            return Err(write_err);
        }
        touched.push(idx);
        applied_count += 1;
    }
    Ok((applied_count, skipped_warnings))
}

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

fn count_drifted_entries(
    config: &AppConfig,
    manifest: &bak_cas::StoredManifest,
    live_entries: &[crate::collect::CollectedEntry],
) -> usize {
    let mut snap_map: BTreeMap<CaseFoldKey, (EntryKind, Option<BlobDigest>)> = BTreeMap::new();
    for entry in &manifest.entries {
        if !matches!(
            bak_core::should_skip_snapshot(&entry.path, config.include_credentials),
            bak_core::SkipDecision::Include
        ) {
            continue;
        }
        snap_map.insert(
            entry.path.case_fold_key(),
            (entry.to_entry_kind(), entry.digest),
        );
    }

    let mut live_map: BTreeMap<CaseFoldKey, (EntryKind, Option<BlobDigest>)> = BTreeMap::new();
    for entry in live_entries {
        let digest = entry.bytes.as_deref().map(sha256_bytes);
        live_map.insert(
            entry.canonical_path.case_fold_key(),
            (entry.kind.clone(), digest),
        );
    }

    let mut keys: BTreeSet<CaseFoldKey> = BTreeSet::new();
    keys.extend(snap_map.keys().cloned());
    keys.extend(live_map.keys().cloned());

    let mut drifted = 0usize;
    for key in keys {
        if snap_map.get(&key) != live_map.get(&key) {
            drifted += 1;
        }
    }
    drifted
}

fn inspect_scheduler_wire(ctx: &AppContext, warnings: &mut Vec<String>) -> SchedulerWire {
    let backend = ctx.scheduler_backend();
    let Ok(slug) = bak_core::ProfileSlug::parse("default") else {
        return SchedulerWire {
            installed: false,
            backend: WireSchedulerBackend::None,
            interval_seconds: None,
            last_run_at: None,
            stale: false,
        };
    };
    let scheduler = NativeScheduler::for_paths(&ctx.paths);
    let status = scheduler.status(&slug).unwrap_or(ScheduleStatus::Unknown);
    let meta = ctx.read_scheduler_meta();

    let (installed, interval_seconds) = match status {
        ScheduleStatus::Installed { enabled, interval } => (
            enabled,
            interval
                .map(interval_to_seconds)
                .or_else(|| meta.as_ref().and_then(|m| m.interval_seconds)),
        ),
        ScheduleStatus::NotInstalled | ScheduleStatus::Unknown => (false, None),
    };

    let last_run_unix = meta.as_ref().and_then(|m| m.last_run_unix);
    let last_run_at = last_run_unix.and_then(|ts| format_rfc3339_utc(ts).ok());
    let now_unix = AppContext::now_unix();
    let stale = if installed {
        match (interval_seconds, last_run_unix) {
            (Some(secs), Some(last)) => {
                let threshold = i64::try_from(secs.saturating_mul(2)).unwrap_or(i64::MAX);
                now_unix.saturating_sub(last) > threshold
            }
            (Some(_), None) => true,
            _ => false,
        }
    } else {
        false
    };
    if stale {
        warnings.push("scheduler heartbeat is overdue".to_owned());
    }

    SchedulerWire {
        installed,
        backend: if installed {
            backend
        } else {
            WireSchedulerBackend::None
        },
        interval_seconds,
        last_run_at,
        stale,
    }
}

fn acquire_store_lock(store: &FlatCasStore, fs: OsFs) -> Result<bak_core::LockGuard, CliError> {
    let state_rel = CanonicalRelPath::parse("state")
        .map_err(|err| CliError::validation(format!("store lock dir: {err}")))?;
    let lock_rel = CanonicalRelPath::parse(SCHEDULER_LOCK_REL)
        .map_err(|err| CliError::validation(format!("store lock path: {err}")))?;
    fs.ensure_private_dir(store.root(), Some(&state_rel))?;
    match fs.try_lock_exclusive(store.root(), &lock_rel) {
        Ok(guard) => Ok(guard),
        Err(FsError::WouldBlock) => Err(CliError::new(
            ErrorCode::LockBusy,
            "lock store: exclusive store lock is already held",
            true,
            Some("retry after the active snapshot operation completes".to_owned()),
        )),
        Err(err) => Err(CliError::from(err)),
    }
}

fn resolve_target_snapshot_id(
    store: &FlatCasStore,
    fs: OsFs,
    explicit: Option<&str>,
) -> Result<SnapshotId, CliError> {
    if let Some(raw) = explicit {
        return SnapshotId::parse(raw)
            .map_err(|err| CliError::validation(format!("restore snapshot id: {err}")));
    }
    store
        .list_manifests(&fs, 1, None)?
        .manifests
        .into_iter()
        .next()
        .map(|m| m.snapshot_id)
        .ok_or_else(|| CliError::env_missing("restore: no snapshots exist in store", None))
}

fn find_latest_pre_restore_id(
    store: &FlatCasStore,
    fs: OsFs,
) -> Result<Option<SnapshotId>, CliError> {
    let mut cursor: Option<String> = None;
    loop {
        let page = store.list_manifests(&fs, 200, cursor.as_deref())?;
        if let Some(found) = page
            .manifests
            .into_iter()
            .find(|m| m.reason == SnapshotReason::PreRestore)
        {
            return Ok(Some(found.snapshot_id));
        }
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => return Ok(None),
        }
    }
}

fn parse_path_filter(raw_paths: &[String]) -> Result<Option<Vec<CanonicalRelPath>>, CliError> {
    if raw_paths.is_empty() {
        return Ok(None);
    }
    let parsed = raw_paths
        .iter()
        .map(|raw| {
            CanonicalRelPath::parse(raw)
                .map_err(|err| CliError::validation(format!("restore path: {err}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some(parsed))
}

fn classify_restore_action(
    desired_kind: &EntryKind,
    desired_digest: Option<BlobDigest>,
    live: &LiveState,
) -> WireRestoreAction {
    match live {
        LiveState::Absent => WireRestoreAction::Create,
        LiveState::Regular { bytes, .. } => {
            if *desired_kind == EntryKind::Regular && desired_digest == Some(sha256_bytes(bytes)) {
                WireRestoreAction::Unchanged
            } else {
                WireRestoreAction::Restore
            }
        }
        LiveState::Symlink { target, .. } => match desired_kind {
            EntryKind::Symlink { target: want } if want == target => WireRestoreAction::Unchanged,
            _ => WireRestoreAction::Restore,
        },
    }
}

fn live_state_fp_item(
    path: &CanonicalRelPath,
    state: &LiveState,
) -> (CaseFoldKey, EntryKind, Option<BlobDigest>) {
    match state {
        LiveState::Absent => (path.case_fold_key(), EntryKind::Regular, None),
        LiveState::Regular { bytes, .. } => (
            path.case_fold_key(),
            EntryKind::Regular,
            Some(sha256_bytes(bytes)),
        ),
        LiveState::Symlink { target, .. } => (
            path.case_fold_key(),
            EntryKind::Symlink {
                target: target.clone(),
            },
            None,
        ),
    }
}

fn mint_token_digest(
    snapshot_id: &SnapshotId,
    now_unix: i64,
    live_fp: &BlobDigest,
    bundle_fp: Option<&BlobDigest>,
) -> BlobDigest {
    let mut payload = Vec::with_capacity(128);
    payload.extend_from_slice(snapshot_id.as_str().as_bytes());
    payload.extend_from_slice(&now_unix.to_le_bytes());
    payload.extend_from_slice(live_fp.as_bytes());
    if let Some(bfp) = bundle_fp {
        payload.extend_from_slice(bfp.as_bytes());
    }
    sha256_bytes(&payload)
}

fn parse_digest_hex(hex: &str) -> Result<BlobDigest, CliError> {
    BlobDigest::parse_hex(bak_core::HashAlgorithm::Sha256, hex)
        .map_err(|err| CliError::new(ErrorCode::CasCorrupt, err.to_string(), false, None))
}

fn validate_label(raw: Option<&str>) -> Result<Option<String>, CliError> {
    let Some(label) = raw else {
        return Ok(None);
    };
    let trimmed = label.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > MAX_LABEL_CHARS
        || trimmed.chars().any(char::is_control)
    {
        return Err(CliError::validation(format!(
            "label must be 1..={MAX_LABEL_CHARS} chars without control characters"
        )));
    }
    Ok(Some(trimmed.to_owned()))
}

const fn map_reason(arg: ReasonArg) -> SnapshotReason {
    match arg {
        ReasonArg::Manual => SnapshotReason::Manual,
        ReasonArg::Scheduled => SnapshotReason::Scheduled,
        ReasonArg::Hook => SnapshotReason::Hook,
        ReasonArg::PreRestore => SnapshotReason::PreRestore,
        ReasonArg::PreExport => SnapshotReason::PreExport,
    }
}

const fn map_interval(arg: IntervalArg) -> (ScheduleInterval, u64) {
    match arg {
        IntervalArg::M5 => (ScheduleInterval::Minutes(5), 300),
        IntervalArg::M15 => (ScheduleInterval::Minutes(15), 900),
        IntervalArg::M30 => (ScheduleInterval::Minutes(30), 1800),
        IntervalArg::H1 => (ScheduleInterval::Hourly, 3600),
    }
}

const fn interval_to_seconds(interval: ScheduleInterval) -> u64 {
    match interval {
        ScheduleInterval::Minutes(m) => (m as u64) * 60,
        ScheduleInterval::Hourly => 3600,
        ScheduleInterval::Daily { .. } => 86_400,
    }
}

fn get_config_value(config: &AppConfig, key: &str) -> Result<String, CliError> {
    match key {
        "include_credentials" => Ok(config.include_credentials.to_string()),
        "debounce_seconds" => Ok(config.debounce_seconds.to_string()),
        "volatile_debounce_seconds" => Ok(config.volatile_debounce_seconds.to_string()),
        "symlink_policy" => Ok(symlink_policy_str(config.symlink_policy).to_owned()),
        _ => Err(CliError::validation(format!(
            "config: unknown or non-allowlisted key '{key}'"
        ))),
    }
}

fn apply_config_set(
    config: &mut AppConfig,
    key: &str,
    value: &str,
    now_unix: i64,
) -> Result<(), CliError> {
    match key {
        "include_credentials" => {
            let enabled = match value {
                "true" => true,
                "false" => false,
                _ => {
                    return Err(CliError::validation(
                        "config set include_credentials: expected 'true' or 'false'",
                    ));
                }
            };
            config.include_credentials = enabled;
            config.include_credentials_enabled_at = enabled.then_some(now_unix);
        }
        "debounce_seconds" => {
            let secs = value.parse::<u64>().map_err(|_| {
                CliError::validation("config set debounce_seconds: expected integer seconds")
            })?;
            config.debounce_seconds = secs;
        }
        "volatile_debounce_seconds" => {
            let secs = value.parse::<u64>().map_err(|_| {
                CliError::validation(
                    "config set volatile_debounce_seconds: expected integer seconds",
                )
            })?;
            config.volatile_debounce_seconds = secs;
        }
        "symlink_policy" => {
            config.symlink_policy = match value {
                "platform-default" => SymlinkPolicy::PlatformDefault,
                "preserve-relative" => SymlinkPolicy::PreserveRelative,
                "copy-content" => SymlinkPolicy::CopyContent,
                "skip" => SymlinkPolicy::Skip,
                _ => {
                    return Err(CliError::validation(
                        "config set symlink_policy: expected platform-default, preserve-relative, copy-content, or skip",
                    ));
                }
            };
        }
        _ => {
            return Err(CliError::validation(format!(
                "config set: unknown or non-allowlisted key '{key}'"
            )));
        }
    }
    config
        .validate()
        .map_err(|err| CliError::from(bak_core::CoreError::Config(err)))
}

const fn symlink_policy_str(policy: SymlinkPolicy) -> &'static str {
    match policy {
        SymlinkPolicy::PlatformDefault => "platform-default",
        SymlinkPolicy::PreserveRelative => "preserve-relative",
        SymlinkPolicy::CopyContent => "copy-content",
        SymlinkPolicy::Skip => "skip",
    }
}

fn config_to_wire(
    action: &'static str,
    config: &AppConfig,
    key: Option<String>,
    value: Option<String>,
) -> ConfigData {
    ConfigData {
        action,
        include_credentials: config.include_credentials,
        include_credentials_enabled_at: AppContext::format_enabled_at(config),
        debounce_seconds: config.debounce_seconds,
        volatile_debounce_seconds: config.volatile_debounce_seconds,
        symlink_policy: symlink_policy_str(config.symlink_policy).to_owned(),
        key,
        value,
    }
}
