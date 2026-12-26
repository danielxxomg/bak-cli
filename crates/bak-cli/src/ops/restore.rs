//! Two-phase atomic restore, rollback, undo, and cross-OS symlink handling.

use super::{
    RestoreActionOutcome, RestoreConfirmInput, RestoreFileOutcome, RestoreOutcome,
    RestorePhaseOutcome, RestorePreviewInput, UseCaseOutput, acquire_store_lock, mint_token_digest,
    parse_digest_hex, parse_path_filter, resolve_target_snapshot_id,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use bak_cas::{
    FlatCasStore, RESTORE_TOKEN_TTL_SECONDS, SnapshotInputEntry, SnapshotRequest,
    compute_live_fingerprint, create_snapshot, find_latest_pre_restore_snapshot,
    format_rfc3339_utc, sha256_bytes,
};
use bak_core::{
    AppConfig, BlobDigest, CanonicalRelPath, CaseFoldKey, EntryKind, FsError, RestorePlan,
    RestoreTarget, RestoreToken, SafeFs, SensitivityClass, SkipDecision, SnapshotId,
    SnapshotReason, SymlinkPolicy, classify_path, should_skip_snapshot,
    validate_relative_symlink_target,
};
use bak_os::EnvPaths;
use zeroize::Zeroizing;

use crate::app::AppContext;
use crate::collect::{
    LiveState, PendingTokenRecord, consume_pending_token, find_pending_token,
    is_allowed_live_copy_source, read_live_state, resolve_live_location, save_pending_token,
};
use crate::wire::{CliError, ErrorCode};

/// Delivery-agnostic input for `bak undo`.
#[derive(Debug, Clone)]
pub(crate) struct UndoInput {
    /// Preview-only mode.
    pub(crate) dry_run: bool,
    /// Optional one-time confirmation token.
    pub(crate) confirm_token: Option<String>,
}

/// Executes the delivery-agnostic restore preview (mints a one-time confirmation token).
///
/// # Errors
///
/// Returns [`CliError`] on missing store/snapshot, invalid path filter, or CAS read failure.
pub(crate) fn use_case_restore_dry_run(
    ctx: &AppContext,
    input: &RestorePreviewInput,
    now_unix: i64,
) -> Result<UseCaseOutput<RestoreOutcome>, CliError> {
    let config = ctx.load_config_readonly()?;
    let store = ctx.open_store_readonly()?.ok_or_else(|| {
        CliError::env_missing(
            "restore: snapshot store does not exist",
            Some("run `bak snap` first to create a snapshot".to_owned()),
        )
    })?;
    let target_id = resolve_target_snapshot_id(&store, ctx.fs, input.snapshot_id.as_deref())?;
    let path_filter = parse_path_filter(&input.paths)?;
    preview_snapshot_restore(
        ctx,
        &store,
        &config,
        "restore",
        &target_id,
        path_filter.as_deref(),
        now_unix,
    )
}

/// Executes the delivery-agnostic confirmed restore apply (token check -> `pre-restore` -> apply).
///
/// # Errors
///
/// Returns [`CliError`] on missing store/snapshot, invalid/expired token (`exit 3`),
/// drift conflict (`exit 3`), or atomic write failure.
pub(crate) fn use_case_restore_confirm(
    ctx: &AppContext,
    input: &RestoreConfirmInput,
    now_unix: i64,
) -> Result<UseCaseOutput<RestoreOutcome>, CliError> {
    let config = ctx.load_config_readonly()?;
    let store = ctx.open_store_readonly()?.ok_or_else(|| {
        CliError::env_missing(
            "restore: snapshot store does not exist",
            Some("run `bak snap` first to create a snapshot".to_owned()),
        )
    })?;
    let target_id = resolve_target_snapshot_id(&store, ctx.fs, input.snapshot_id.as_deref())?;
    let path_filter = parse_path_filter(&input.paths)?;
    apply_snapshot_restore(
        ctx,
        &store,
        &config,
        "restore",
        &target_id,
        path_filter.as_deref(),
        &input.confirm_token,
        now_unix,
    )
}

/// Executes the delivery-agnostic `bak undo` (shorthand targeting the latest `pre-restore` snapshot).
///
/// # Errors
///
/// Returns [`CliError`] if no `pre-restore` snapshot exists, token expired, or drift occurred.
pub(crate) fn use_case_undo(
    ctx: &AppContext,
    input: &UndoInput,
    now_unix: i64,
) -> Result<UseCaseOutput<RestoreOutcome>, CliError> {
    let config = ctx.load_config_readonly()?;
    let store = ctx.open_store_readonly()?.ok_or_else(|| {
        CliError::env_missing(
            "undo: snapshot store does not exist",
            Some("no pre-restore safety snapshot is available".to_owned()),
        )
    })?;
    let target_id = if let Some(ref token_str) = input.confirm_token
        && !input.dry_run
    {
        let record = find_pending_token(&store, ctx.fs, token_str)?
            .filter(|r| r.kind == "undo")
            .ok_or_else(|| {
                CliError::token_expired("undo: confirmation token not found or expired")
            })?;
        SnapshotId::parse(&record.snapshot_id)
            .map_err(|err| CliError::validation(format!("undo snapshot id: {err}")))?
    } else {
        find_latest_pre_restore_snapshot(&store, &ctx.fs)?.ok_or_else(|| {
            CliError::env_missing(
                "undo: no pre-restore safety snapshot found",
                Some("run `bak restore` first to create a pre-restore safety snapshot".to_owned()),
            )
        })?
    };

    if input.dry_run || input.confirm_token.is_none() {
        return preview_snapshot_restore(ctx, &store, &config, "undo", &target_id, None, now_unix);
    }

    let token_str = input.confirm_token.as_deref().unwrap_or_default();
    apply_snapshot_restore(
        ctx, &store, &config, "undo", &target_id, None, token_str, now_unix,
    )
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
) -> Result<UseCaseOutput<RestoreOutcome>, CliError> {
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
                files.push(RestoreFileOutcome {
                    path: entry.path.as_str().to_owned(),
                    action: RestoreActionOutcome::SkipCredential,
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
        if let EntryKind::Symlink { ref target } = kind {
            if !is_safe_symlink_target(&ctx.paths, &ctx.env_overrides, &entry.path, target) {
                warnings.push(format!(
                    "symlink '{}' has non-relative or root-escaping target and will be skipped (existing entry preserved)",
                    entry.path.as_str()
                ));
            } else if config.symlink_policy == SymlinkPolicy::Skip {
                warnings.push(format!(
                    "symlink '{}' will be skipped (symlink_policy=skip; existing entry preserved)",
                    entry.path.as_str()
                ));
            }
        }
        let action = classify_restore_action(&kind, entry.digest, &state);
        live_fp_items.push(live_state_fp_item(&entry.path, &state));
        let is_credential = !matches!(classify_path(&entry.path, &[]), SensitivityClass::Clean);
        files.push(RestoreFileOutcome {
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

    Ok(UseCaseOutput::with_warnings(
        RestoreOutcome {
            phase: RestorePhaseOutcome::Preview,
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
) -> Result<UseCaseOutput<RestoreOutcome>, CliError> {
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
                files.push(RestoreFileOutcome {
                    path: entry.path.as_str().to_owned(),
                    action: RestoreActionOutcome::SkipCredential,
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
        files.push(RestoreFileOutcome {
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
    let (applied_count, skipped_symlink_warnings) = apply_targets_with_rollback(
        ctx,
        store,
        &apply_targets,
        &payloads,
        &rollback,
        ApplyPolicy {
            symlink_policy: config.symlink_policy,
            include_credentials: config.include_credentials,
        },
    )?;
    consume_pending_token(store, ctx.fs, provided_token, now_unix)?;
    warnings.extend(skipped_symlink_warnings);

    if skipped_credential_count > 0 {
        warnings.push(format!(
            "{skipped_credential_count} credential-flagged file(s) skipped because include_credentials is false"
        ));
    }

    Ok(UseCaseOutput::with_warnings(
        RestoreOutcome {
            phase: RestorePhaseOutcome::Applied,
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

pub(crate) enum RollbackEntry {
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

pub(crate) fn capture_safety_snapshot_multi(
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
                safety_inputs.push(SnapshotInputEntry::regular(
                    path.clone(),
                    bytes.to_vec(),
                    mode,
                    mtime_unix,
                ));
                rollback.push(RollbackEntry::Regular { path, digest, mode });
            }
            LiveState::Symlink {
                target,
                mode,
                mtime_unix,
            } => {
                safety_inputs.push(SnapshotInputEntry::symlink(
                    path.clone(),
                    target.clone(),
                    mode,
                    mtime_unix,
                ));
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

#[derive(Debug, Clone, Copy)]
pub(crate) struct ApplyPolicy {
    pub(crate) symlink_policy: SymlinkPolicy,
    pub(crate) include_credentials: bool,
}

struct BatchRegularSource {
    payload_idx: usize,
    mode: u32,
}

enum CopySourceResult {
    Found {
        bytes: Zeroizing<Vec<u8>>,
        mode: u32,
    },
    Skipped(String),
}

enum SymlinkWriteOutcome {
    Created,
    Unsupported,
}

pub(crate) fn is_safe_symlink_target(
    paths: &EnvPaths,
    env_overrides: &[(String, String)],
    canonical_path: &CanonicalRelPath,
    target: &str,
) -> bool {
    resolve_live_location(paths, env_overrides, canonical_path)
        .is_some_and(|loc| validate_relative_symlink_target(&loc.rel_path, target).is_ok())
}

fn resolve_relative_target(link_rel: &CanonicalRelPath, target: &str) -> Option<CanonicalRelPath> {
    validate_relative_symlink_target(link_rel, target).ok()?;
    let mut segments: Vec<&str> = link_rel
        .parent()
        .map_or_else(Vec::new, |parent| parent.split('/').collect());
    let normalized = target.replace('\\', "/");
    for segment in normalized.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                let _ = segments.pop()?;
            }
            seg => segments.push(seg),
        }
    }
    if segments.is_empty() {
        return None;
    }
    CanonicalRelPath::parse(&segments.join("/")).ok()
}

fn canonical_for_live_location(
    paths: &EnvPaths,
    base_dir: &Path,
    rel_path: &CanonicalRelPath,
) -> Option<CanonicalRelPath> {
    let raw = if base_dir == paths.config_root {
        format!(".config/{}", rel_path.as_str())
    } else if base_dir == paths.data_root {
        format!(".local/share/{}", rel_path.as_str())
    } else {
        rel_path.as_str().to_owned()
    };
    CanonicalRelPath::parse(&raw).ok()
}

const fn sanitize_copied_mode(mode: u32) -> u32 {
    let perms = mode & 0o777;
    if perms == 0 || perms == 0o777 {
        0o600
    } else {
        perms
    }
}

fn build_batch_regular_map(
    paths: &EnvPaths,
    env_overrides: &[(String, String)],
    targets: &[RestoreTarget],
) -> BTreeMap<(PathBuf, CaseFoldKey), BatchRegularSource> {
    let mut map = BTreeMap::new();
    for (idx, target) in targets.iter().enumerate() {
        if target.kind == EntryKind::Regular
            && let Some(loc) = resolve_live_location(paths, env_overrides, &target.path)
        {
            map.insert(
                (loc.base_dir, loc.rel_path.case_fold_key()),
                BatchRegularSource {
                    payload_idx: idx,
                    mode: target.mode,
                },
            );
        }
    }
    map
}

#[expect(
    clippy::too_many_arguments,
    reason = "explicitly injects env overrides alongside EnvPaths and SafeFs for isolated tests"
)]
fn resolve_copy_source<F: SafeFs>(
    paths: &EnvPaths,
    env_overrides: &[(String, String)],
    fs: &F,
    link_path: &CanonicalRelPath,
    link_target: &str,
    batch_regular: &BTreeMap<(PathBuf, CaseFoldKey), BatchRegularSource>,
    payloads: &[Option<Zeroizing<Vec<u8>>>],
    include_credentials: bool,
) -> CopySourceResult {
    let Some(loc) = resolve_live_location(paths, env_overrides, link_path) else {
        return CopySourceResult::Skipped(format!(
            "skipped symlink '{}': unable to resolve live location",
            link_path.as_str()
        ));
    };
    let Some(target_rel) = resolve_relative_target(&loc.rel_path, link_target) else {
        return CopySourceResult::Skipped(format!(
            "skipped symlink '{}' with non-relative or root-escaping target (existing entry preserved)",
            link_path.as_str()
        ));
    };

    let target_canonical = canonical_for_live_location(paths, &loc.base_dir, &target_rel);
    if let Some(ref canonical) = target_canonical
        && !matches!(
            should_skip_snapshot(canonical, include_credentials),
            SkipDecision::Include
        )
    {
        return CopySourceResult::Skipped(format!(
            "skipped symlink '{}': resolved copy target is excluded by policy",
            link_path.as_str()
        ));
    }

    if let Some(src) = batch_regular.get(&(loc.base_dir.clone(), target_rel.case_fold_key())) {
        let bytes = payloads
            .get(src.payload_idx)
            .and_then(Option::as_deref)
            .map_or_else(Vec::new, Clone::clone);
        return CopySourceResult::Found {
            bytes: Zeroizing::new(bytes),
            mode: sanitize_copied_mode(src.mode),
        };
    }

    read_copy_source_from_live(
        fs,
        link_path,
        &loc.base_dir,
        &target_rel,
        target_canonical.as_ref(),
        include_credentials,
    )
}

fn read_copy_source_from_live<F: SafeFs>(
    fs: &F,
    link_path: &CanonicalRelPath,
    base_dir: &Path,
    target_rel: &CanonicalRelPath,
    target_canonical: Option<&CanonicalRelPath>,
    include_credentials: bool,
) -> CopySourceResult {
    let skip = |reason: &str| {
        CopySourceResult::Skipped(format!(
            "skipped symlink '{}': {reason}",
            link_path.as_str()
        ))
    };
    if !matches!(
        should_skip_snapshot(target_rel, include_credentials),
        SkipDecision::Include
    ) {
        return skip("resolved copy target is excluded by policy");
    }
    if target_canonical.is_none_or(|canonical| !is_allowed_live_copy_source(canonical)) {
        return skip("resolved copy target is outside tracked agent directories");
    }
    if !base_dir.exists() {
        return skip("copy target does not exist");
    }
    let Ok(root) = AppContext::verify_existing_dir(base_dir) else {
        return skip("copy target root could not be verified");
    };
    let meta = match fs.metadata(&root, target_rel) {
        Ok(m) => m,
        Err(FsError::NotFound) => return skip("copy target does not exist"),
        Err(FsError::SymlinkRefused) => return skip("refusing to follow nested symlink target"),
        Err(_) => return skip("copy target could not be inspected safely"),
    };
    match meta.kind {
        EntryKind::Regular => {}
        EntryKind::Symlink { .. } => return skip("refusing to follow nested symlink target"),
    }
    match fs.read_file(&root, target_rel) {
        Ok(bytes) => CopySourceResult::Found {
            bytes: Zeroizing::new(bytes),
            mode: sanitize_copied_mode(meta.mode),
        },
        Err(FsError::SymlinkRefused) => skip("refusing to follow nested symlink target"),
        Err(FsError::NotFound) => skip("copy target does not exist"),
        Err(_) => skip("copy target could not be read safely"),
    }
}

pub(crate) fn write_regular_with_fs<F: SafeFs>(
    paths: &EnvPaths,
    env_overrides: &[(String, String)],
    fs: &F,
    canonical_path: &CanonicalRelPath,
    bytes: &[u8],
    mode: u32,
) -> Result<(), CliError> {
    let loc = resolve_live_location(paths, env_overrides, canonical_path)
        .ok_or_else(|| CliError::validation("resolve live target path failed"))?;
    let root = AppContext::ensure_private_parent_for(&loc.base_dir, &loc.rel_path, fs, "restore")?;
    fs.write_atomic(&root, &loc.rel_path, bytes, mode)?;
    Ok(())
}

enum SymlinkBackup {
    Regular {
        bytes: Zeroizing<Vec<u8>>,
        mode: u32,
    },
    Symlink {
        target: String,
    },
}

fn read_symlink_backup<F: SafeFs>(
    fs: &F,
    root: &bak_core::VerifiedRoot,
    rel: &CanonicalRelPath,
) -> Result<Option<SymlinkBackup>, CliError> {
    let meta = match fs.metadata(root, rel) {
        Ok(m) => m,
        Err(FsError::NotFound) => return Ok(None),
        Err(err) => return Err(CliError::from(err)),
    };
    match meta.kind {
        EntryKind::Regular => {
            let bytes = Zeroizing::new(fs.read_file(root, rel)?);
            Ok(Some(SymlinkBackup::Regular {
                bytes,
                mode: meta.mode,
            }))
        }
        EntryKind::Symlink { .. } => {
            let target = fs.read_link(root, rel)?;
            Ok(Some(SymlinkBackup::Symlink { target }))
        }
    }
}

fn restore_symlink_backup<F: SafeFs>(
    fs: &F,
    root: &bak_core::VerifiedRoot,
    rel: &CanonicalRelPath,
    backup: SymlinkBackup,
) -> Result<(), FsError> {
    match backup {
        SymlinkBackup::Regular { bytes, mode } => fs.write_atomic(root, rel, &bytes, mode),
        SymlinkBackup::Symlink { target } => fs.create_symlink_relative(root, rel, &target),
    }
}

fn try_create_symlink_with_fs<F: SafeFs>(
    paths: &EnvPaths,
    env_overrides: &[(String, String)],
    fs: &F,
    canonical_path: &CanonicalRelPath,
    target: &str,
) -> Result<SymlinkWriteOutcome, CliError> {
    let loc = resolve_live_location(paths, env_overrides, canonical_path)
        .ok_or_else(|| CliError::validation("resolve live symlink target path failed"))?;
    validate_relative_symlink_target(&loc.rel_path, target)
        .map_err(|_| CliError::from(FsError::SymlinkRefused))?;
    let root = AppContext::ensure_private_parent_for(&loc.base_dir, &loc.rel_path, fs, "restore")?;
    // Attempt symlink creation before removing any existing live entry so an
    // `FsError::Unsupported` response (e.g. Windows without Developer Mode)
    // never deletes the user's pre-existing file. When replacing an existing
    // entry on Unix, capture a backup first and restore it if replacement fails.
    match fs.create_symlink_relative(&root, &loc.rel_path, target) {
        Ok(()) => Ok(SymlinkWriteOutcome::Created),
        Err(FsError::Unsupported) => Ok(SymlinkWriteOutcome::Unsupported),
        Err(first_err) => {
            let Some(backup) = read_symlink_backup(fs, &root, &loc.rel_path)? else {
                return Err(CliError::from(first_err));
            };
            match fs.remove_file(&root, &loc.rel_path) {
                Ok(()) | Err(FsError::NotFound) => {}
                Err(err) => return Err(CliError::from(err)),
            }
            match fs.create_symlink_relative(&root, &loc.rel_path, target) {
                Ok(()) => Ok(SymlinkWriteOutcome::Created),
                Err(FsError::Unsupported) => {
                    if let Err(rb_err) = restore_symlink_backup(fs, &root, &loc.rel_path, backup) {
                        return Err(CliError::new(
                            ErrorCode::IoError,
                            format!(
                                "replace symlink unsupported and restoring previous entry failed: {rb_err}"
                            ),
                            false,
                            Some(
                                "inspect the affected file and restore from the pre-restore safety snapshot"
                                    .to_owned(),
                            ),
                        ));
                    }
                    Ok(SymlinkWriteOutcome::Unsupported)
                }
                Err(err) => {
                    if let Err(rb_err) = restore_symlink_backup(fs, &root, &loc.rel_path, backup) {
                        return Err(CliError::new(
                            ErrorCode::IoError,
                            format!(
                                "replace symlink failed ({err}) and restoring previous entry failed ({rb_err})"
                            ),
                            false,
                            Some(
                                "inspect the affected file and restore from the pre-restore safety snapshot"
                                    .to_owned(),
                            ),
                        ));
                    }
                    Err(CliError::from(err))
                }
            }
        }
    }
}

fn remove_entry_with_fs<F: SafeFs>(
    paths: &EnvPaths,
    env_overrides: &[(String, String)],
    fs: &F,
    canonical_path: &CanonicalRelPath,
) -> Result<(), CliError> {
    let Some(loc) = resolve_live_location(paths, env_overrides, canonical_path) else {
        return Ok(());
    };
    if !loc.base_dir.exists() {
        return Ok(());
    }
    let root = AppContext::verify_existing_dir(&loc.base_dir)?;
    match fs.remove_file(&root, &loc.rel_path) {
        Ok(()) | Err(FsError::NotFound) => Ok(()),
        Err(err) => Err(CliError::from(err)),
    }
}

pub(crate) fn apply_targets_with_rollback(
    ctx: &AppContext,
    store: &FlatCasStore,
    targets: &[RestoreTarget],
    payloads: &[Option<Zeroizing<Vec<u8>>>],
    rollback: &[RollbackEntry],
    policy: ApplyPolicy,
) -> Result<(usize, Vec<String>), CliError> {
    apply_targets_with_fs(
        &ctx.paths,
        &ctx.env_overrides,
        store,
        &ctx.fs,
        targets,
        payloads,
        rollback,
        policy,
    )
}

fn regular_matches_live<F: SafeFs>(
    paths: &EnvPaths,
    env_overrides: &[(String, String)],
    fs: &F,
    canonical_path: &CanonicalRelPath,
    expected_bytes: &[u8],
    expected_mode: u32,
) -> bool {
    let Some(loc) = resolve_live_location(paths, env_overrides, canonical_path) else {
        return false;
    };
    if !loc.base_dir.exists() {
        return false;
    }
    let Ok(root) = AppContext::verify_existing_dir(&loc.base_dir) else {
        return false;
    };
    let Ok(meta) = fs.metadata(&root, &loc.rel_path) else {
        return false;
    };
    if meta.kind != EntryKind::Regular || meta.size != expected_bytes.len() as u64 {
        return false;
    }
    #[cfg(unix)]
    if (meta.mode & 0o777) != (expected_mode & 0o777) {
        return false;
    }
    #[cfg(not(unix))]
    let _ = expected_mode;
    fs.read_file(&root, &loc.rel_path)
        .is_ok_and(|existing| existing == expected_bytes)
}

#[expect(
    clippy::too_many_arguments,
    reason = "explicitly injects env overrides alongside EnvPaths and SafeFs for isolated tests"
)]
#[expect(
    clippy::too_many_lines,
    reason = "apply loop enforces symlink policy, OS fallbacks, and reverse-order rollback"
)]
pub(crate) fn apply_targets_with_fs<F: SafeFs>(
    paths: &EnvPaths,
    env_overrides: &[(String, String)],
    store: &FlatCasStore,
    fs: &F,
    targets: &[RestoreTarget],
    payloads: &[Option<Zeroizing<Vec<u8>>>],
    rollback: &[RollbackEntry],
    policy: ApplyPolicy,
) -> Result<(usize, Vec<String>), CliError> {
    let batch_regular = build_batch_regular_map(paths, env_overrides, targets);
    let mut touched = Vec::with_capacity(targets.len());
    let mut applied_count = 0usize;
    let mut warnings = Vec::new();
    for (idx, (target, payload)) in targets.iter().zip(payloads.iter()).enumerate() {
        let res = match &target.kind {
            EntryKind::Regular => {
                let bytes = payload.as_deref().map_or(&[][..], Vec::as_slice);
                if regular_matches_live(paths, env_overrides, fs, &target.path, bytes, target.mode)
                {
                    continue;
                }
                write_regular_with_fs(paths, env_overrides, fs, &target.path, bytes, target.mode)
            }
            EntryKind::Symlink { target: link } => {
                // Unconditional security invariant: reject non-relative or escaping symlink targets under every policy.
                if !is_safe_symlink_target(paths, env_overrides, &target.path, link) {
                    warnings.push(format!(
                        "skipped symlink '{}' with non-relative or root-escaping target (existing entry preserved)",
                        target.path.as_str()
                    ));
                    continue;
                }
                match policy.symlink_policy {
                    SymlinkPolicy::Skip => {
                        warnings.push(format!(
                            "skipped symlink '{}' (symlink_policy=skip; existing entry preserved)",
                            target.path.as_str()
                        ));
                        continue;
                    }
                    SymlinkPolicy::CopyContent => match resolve_copy_source(
                        paths,
                        env_overrides,
                        fs,
                        &target.path,
                        link,
                        &batch_regular,
                        payloads,
                        policy.include_credentials,
                    ) {
                        CopySourceResult::Found { bytes, mode } => {
                            let write_res = write_regular_with_fs(
                                paths,
                                env_overrides,
                                fs,
                                &target.path,
                                &bytes,
                                mode,
                            );
                            if write_res.is_ok() {
                                warnings.push(format!(
                                    "materialized symlink '{}' as regular file copy (symlink_policy=copy-content)",
                                    target.path.as_str()
                                ));
                            }
                            write_res
                        }
                        CopySourceResult::Skipped(msg) => {
                            warnings.push(msg);
                            continue;
                        }
                    },
                    SymlinkPolicy::PreserveRelative => {
                        match try_create_symlink_with_fs(
                            paths,
                            env_overrides,
                            fs,
                            &target.path,
                            link,
                        ) {
                            Ok(SymlinkWriteOutcome::Created) => Ok(()),
                            Ok(SymlinkWriteOutcome::Unsupported) => {
                                warnings.push(format!(
                                    "skipped symlink '{}': OS does not support relative symlinks (set symlink_policy = \"copy-content\" or enable Developer Mode on Windows)",
                                    target.path.as_str()
                                ));
                                continue;
                            }
                            Err(err) => Err(err),
                        }
                    }
                    SymlinkPolicy::PlatformDefault => {
                        match try_create_symlink_with_fs(
                            paths,
                            env_overrides,
                            fs,
                            &target.path,
                            link,
                        ) {
                            Ok(SymlinkWriteOutcome::Created) => Ok(()),
                            Ok(SymlinkWriteOutcome::Unsupported) => match resolve_copy_source(
                                paths,
                                env_overrides,
                                fs,
                                &target.path,
                                link,
                                &batch_regular,
                                payloads,
                                policy.include_credentials,
                            ) {
                                CopySourceResult::Found { bytes, mode } => {
                                    let write_res = write_regular_with_fs(
                                        paths,
                                        env_overrides,
                                        fs,
                                        &target.path,
                                        &bytes,
                                        mode,
                                    );
                                    if write_res.is_ok() {
                                        warnings.push(format!(
                                            "materialized symlink '{}' as regular file copy (symlinks unsupported on this platform)",
                                            target.path.as_str()
                                        ));
                                    }
                                    write_res
                                }
                                CopySourceResult::Skipped(msg) => {
                                    warnings.push(format!(
                                        "{msg} (symlinks unsupported on this platform)"
                                    ));
                                    continue;
                                }
                            },
                            Err(err) => Err(err),
                        }
                    }
                }
            }
        };
        if let Err(write_err) = res {
            let mut rollback_errors = Vec::new();
            for &prev_idx in touched.iter().rev() {
                let rb_res = match &rollback[prev_idx] {
                    RollbackEntry::Remove(path) => {
                        remove_entry_with_fs(paths, env_overrides, fs, path)
                    }
                    RollbackEntry::Regular { path, digest, mode } => store
                        .get_blob_verified(fs, digest)
                        .map_err(CliError::from)
                        .and_then(|raw| {
                            let raw = Zeroizing::new(raw);
                            write_regular_with_fs(paths, env_overrides, fs, path, &raw, *mode)
                        }),
                    RollbackEntry::Symlink { path, target: link } => {
                        match try_create_symlink_with_fs(paths, env_overrides, fs, path, link) {
                            Ok(SymlinkWriteOutcome::Created) => Ok(()),
                            Ok(SymlinkWriteOutcome::Unsupported) => {
                                Err(CliError::from(FsError::Unsupported))
                            }
                            Err(err) => Err(err),
                        }
                    }
                };
                if let Err(rb_err) = rb_res {
                    rollback_errors.push(rb_err.message);
                }
            }
            if rollback_errors.is_empty() {
                return Err(CliError::new(
                    ErrorCode::IoError,
                    format!(
                        "apply restore: write failed and touched files were rolled back: {}",
                        write_err.message
                    ),
                    false,
                    None,
                ));
            }
            return Err(CliError::new(
                ErrorCode::IoError,
                format!(
                    "apply restore: write failed ({}) and rollback failed ({})",
                    write_err.message,
                    rollback_errors.join("; ")
                ),
                false,
                Some(
                    "inspect affected files and restore from the pre-restore safety snapshot"
                        .to_owned(),
                ),
            ));
        }
        touched.push(idx);
        applied_count += 1;
    }
    Ok((applied_count, warnings))
}

pub(crate) fn classify_restore_action(
    desired_kind: &EntryKind,
    desired_digest: Option<BlobDigest>,
    live: &LiveState,
) -> RestoreActionOutcome {
    match live {
        LiveState::Absent => RestoreActionOutcome::Create,
        LiveState::Regular { bytes, .. } => {
            if *desired_kind == EntryKind::Regular && desired_digest == Some(sha256_bytes(bytes)) {
                RestoreActionOutcome::Unchanged
            } else {
                RestoreActionOutcome::Restore
            }
        }
        LiveState::Symlink { target, .. } => match desired_kind {
            EntryKind::Symlink { target: want } if want == target => {
                RestoreActionOutcome::Unchanged
            }
            _ => RestoreActionOutcome::Restore,
        },
    }
}

pub(crate) fn live_state_fp_item(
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
