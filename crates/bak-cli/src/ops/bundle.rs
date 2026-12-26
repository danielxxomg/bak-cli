//! Encrypted portable bundle export and in-memory two-phase import use cases.

use super::restore::{
    ApplyPolicy, apply_targets_with_rollback, capture_safety_snapshot_multi,
    classify_restore_action, is_safe_symlink_target, live_state_fp_item,
};
use super::{
    ExportOutcome, ImportFileOutcome, ImportOutcome, MAX_PASSPHRASE_BYTES, RestorePhaseOutcome,
    UseCaseOutput, acquire_store_lock, mint_token_digest, parse_digest_hex,
};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use bak_cas::{
    DEFAULT_MAX_BUNDLE_BYTES, FlatCasStore, LightweightScanner, RESTORE_TOKEN_TTL_SECONDS,
    SnapshotRequest, compute_live_fingerprint, create_snapshot,
    export_encrypted_bundle_with_platform, export_plain_dir, format_rfc3339_utc,
    import_encrypted_bundle, sha256_bytes,
};
use bak_core::{
    AppConfig, BlobDigest, BundleCipher, CanonicalRelPath, CaseFoldKey, CleanScanProof,
    CredentialExportAck, DecryptionSpec, EncryptionSpec, EntryKind, EntryMeta, ExportEntry,
    ExportPlan, FsError, HARNESS_SPECS, ImportLimits, OsPlatform, RestorePlan, RestoreTarget,
    RestoreToken, SafeFs, SecretBytes, SensitivityClass, SnapshotId, SnapshotReason, SymlinkPolicy,
    classify_path,
};
use bak_os::OsFs;
use zeroize::Zeroizing;

use crate::app::AppContext;
use crate::collect::{
    PendingTokenRecord, agent_for_canonical_path, collect_authored_entries, consume_pending_token,
    find_pending_token, placeholder_target_for_path, read_live_state, save_pending_token,
};
use crate::wire::{CliError, ErrorCode};

/// Delivery-agnostic input for `bak export`.
#[expect(
    clippy::struct_excessive_bools,
    reason = "plain DTO mirrors export policy flags without clap coupling"
)]
#[derive(Debug, Clone)]
pub(crate) struct ExportInput {
    /// Destination bundle file or plain-dir path.
    pub(crate) out: Option<PathBuf>,
    /// Optional immutable sync-folder destination directory (`age` encryption required).
    pub(crate) to: Option<PathBuf>,
    /// Optional post-quantum `age` recipient string.
    pub(crate) recipient: Option<String>,
    /// Read passphrase from stdin when `true`.
    pub(crate) passphrase_stdin: bool,
    /// Prompt interactively for passphrase without echo (twice to confirm) when `true`.
    pub(crate) passphrase_prompt: bool,
    /// Unencrypted directory export flag (clean non-credential stores only).
    pub(crate) plain_dir: bool,
    /// Explicit credential opt-in flag.
    pub(crate) include_credentials: bool,
    /// Secondary credential confirmation flag.
    pub(crate) confirm_credentials: bool,
    /// Validate policy without writing output.
    pub(crate) dry_run: bool,
}

/// Delivery-agnostic input for `bak import`.
#[expect(
    clippy::struct_excessive_bools,
    reason = "plain DTO mirrors import policy flags without clap coupling"
)]
#[derive(Debug, Clone)]
pub(crate) struct ImportInput {
    /// Encrypted bundle file path.
    pub(crate) path: PathBuf,
    /// Optional `age` private identity file path.
    pub(crate) identity: Option<PathBuf>,
    /// Read decryption passphrase from stdin when `true`.
    pub(crate) passphrase_stdin: bool,
    /// Prompt interactively for decryption passphrase without echo when `true`.
    pub(crate) passphrase_prompt: bool,
    /// Allow importing credential-flagged entries.
    pub(crate) include_credentials: bool,
    /// Preview-only mode.
    pub(crate) dry_run: bool,
    /// One-time preview confirmation token.
    pub(crate) confirm_token: Option<String>,
    /// Optional agent harness slugs restricting imported entries.
    pub(crate) agents: Vec<String>,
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
pub(crate) fn use_case_export(
    ctx: &AppContext,
    input: &ExportInput,
    cipher: &(impl BundleCipher + 'static),
    now_unix: i64,
) -> Result<UseCaseOutput<ExportOutcome>, CliError> {
    let config = ctx.load_config_readonly()?;
    validate_export_policy(&config, input)?;

    let scanner = LightweightScanner::new();
    let include_creds = input.include_credentials && input.confirm_credentials;
    // Prompt (and fail on non-TTY / empty / mismatch) before creating store dirs or snapshots.
    let early_spec = if !input.plain_dir && input.passphrase_prompt {
        Some(read_encryption_spec(input)?)
    } else {
        None
    };

    if input.dry_run {
        let prepared = prepare_export_dry_run(ctx, &config, now_unix, &scanner)?;
        return finish_export_dry_run(input, &prepared, include_creds, now_unix, early_spec);
    }

    let store = ctx.ensure_store()?;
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
    let prepared = load_export_from_manifest(ctx, &store, &manifest, &scanner)?;

    if input.plain_dir {
        let out_path = input
            .out
            .as_deref()
            .ok_or_else(|| CliError::validation("export plain dir: --out <dir> is required"))?;
        let proof = CleanScanProof::from_zero_hits(prepared.scan_hit_count)
            .map_err(|err| CliError::from(bak_core::CoreError::Export(err)))?;
        let plan =
            ExportPlan::new_excluding_credentials(prepared.snapshot_id.clone(), prepared.entries);
        let skipped = plan.skipped_credentials().len() as u64;
        let out_root = AppContext::ensure_verified_dir(out_path, "export plain dir")?;
        let entry_count = export_plain_dir(&store, &ctx.fs, &out_root, plan, proof)? as u64;
        return Ok(UseCaseOutput::new(ExportOutcome {
            mode: "plain-dir",
            snapshot_id: prepared.snapshot_id.as_str().to_owned(),
            dry_run: false,
            entry_count,
            plaintext_bytes: prepared.total_bytes,
            ciphertext_bytes: None,
            contains_credentials: false,
            skipped_credential_count: skipped,
            bundle_filename: None,
            bundle_sha256: None,
            checksum_file_written: None,
        }));
    }

    let spec = match early_spec {
        Some(spec) => spec,
        None => read_encryption_spec(input)?,
    };
    let sealed = seal_export_plan(&prepared, spec, include_creds, input)?;
    let (out_root, out_rel, to_filename) =
        resolve_export_destination(&ctx.fs, input, &prepared.snapshot_id, now_unix)?;
    let platform_tag = platform_str(ctx.paths.platform);
    let stage_bundle_rel = if to_filename.is_some() {
        Some(
            CanonicalRelPath::parse(&format!(
                ".bak-stage-{}-{now_unix}-{}.age.tmp",
                prepared.snapshot_id.as_str(),
                std::process::id()
            ))
            .map_err(|err| CliError::validation(format!("export staging filename: {err}")))?,
        )
    } else {
        None
    };
    let mut stage_guard = StageFilesGuard {
        fs: &ctx.fs,
        root: &out_root,
        rels: stage_bundle_rel.iter().cloned().collect(),
    };
    let write_rel = stage_bundle_rel.as_ref().unwrap_or(&out_rel);
    let meta = match sealed {
        SealedExportPlan::Excluded(plan) => export_encrypted_bundle_with_platform(
            &store,
            &ctx.fs,
            &out_root,
            write_rel,
            plan,
            cipher,
            now_unix,
            DEFAULT_MAX_BUNDLE_BYTES,
            Some(platform_tag),
        )?,
        SealedExportPlan::Included(plan) => export_encrypted_bundle_with_platform(
            &store,
            &ctx.fs,
            &out_root,
            write_rel,
            plan,
            cipher,
            now_unix,
            DEFAULT_MAX_BUNDLE_BYTES,
            Some(platform_tag),
        )?,
    };

    let (bundle_filename, bundle_sha256, checksum_file_written) = if let (
        Some(filename),
        Some(stage_rel),
    ) =
        (to_filename, stage_bundle_rel.as_ref())
    {
        let hex = BlobDigest::sha256(meta.ciphertext_sha256).to_hex();
        let sidecar_rel = CanonicalRelPath::parse(&format!("{filename}.sha256"))
            .map_err(|err| CliError::validation(format!("export checksum sidecar: {err}")))?;
        let sidecar_stage_rel = CanonicalRelPath::parse(&format!(
            ".bak-stage-{}-{now_unix}-{}.sha256.tmp",
            prepared.snapshot_id.as_str(),
            std::process::id()
        ))
        .map_err(|err| CliError::validation(format!("export sidecar staging: {err}")))?;
        let sidecar_body = format!("{hex}  {filename}\n");
        stage_guard.rels.push(sidecar_stage_rel.clone());
        ctx.fs.write_atomic(
            &out_root,
            &sidecar_stage_rel,
            sidecar_body.as_bytes(),
            0o600,
        )?;
        if !ctx.fs.publish_no_clobber(&out_root, stage_rel, &out_rel)? {
            return Err(CliError::validation_with_hint(
                "export destination: immutable bundle file already exists",
                "wait one second or choose another directory so existing backups are never overwritten",
            ));
        }
        match ctx
            .fs
            .publish_no_clobber(&out_root, &sidecar_stage_rel, &sidecar_rel)
        {
            Ok(true) => {}
            Ok(false) => {
                let _ = ctx.fs.remove_file(&out_root, &out_rel);
                return Err(CliError::validation(
                    "export destination: checksum sidecar file already exists",
                ));
            }
            Err(err) => {
                let _ = ctx.fs.remove_file(&out_root, &out_rel);
                return Err(CliError::from(err));
            }
        }
        (Some(filename), Some(hex), Some(true))
    } else {
        (None, None, None)
    };
    drop(stage_guard);

    let mut warnings = Vec::new();
    if meta.contains_credentials {
        warnings.push("exported bundle contains credentials (encrypted with age)".to_owned());
    }

    Ok(UseCaseOutput::with_warnings(
        ExportOutcome {
            mode: "age",
            snapshot_id: prepared.snapshot_id.as_str().to_owned(),
            dry_run: false,
            entry_count: meta.entry_count as u64,
            plaintext_bytes: prepared.total_bytes,
            ciphertext_bytes: Some(meta.ciphertext_bytes),
            contains_credentials: meta.contains_credentials,
            skipped_credential_count: meta.skipped_credentials.len() as u64,
            bundle_filename,
            bundle_sha256,
            checksum_file_written,
        },
        warnings,
    ))
}

struct PreparedExport {
    snapshot_id: SnapshotId,
    entries: Vec<ExportEntry>,
    scan_hit_count: usize,
    total_bytes: u64,
}

fn prepare_export_dry_run(
    ctx: &AppContext,
    config: &AppConfig,
    now_unix: i64,
    scanner: &LightweightScanner,
) -> Result<PreparedExport, CliError> {
    let store_opt = ctx.open_store_readonly()?;
    let latest_manifest = match store_opt.as_ref() {
        Some(store) => store
            .list_manifests(&ctx.fs, 1, None)?
            .manifests
            .into_iter()
            .next(),
        None => None,
    };
    let collected = collect_authored_entries(ctx, config, None)?;
    if !collected.entries.is_empty() {
        let mut entries = Vec::with_capacity(collected.entries.len());
        let mut scan_hit_count = 0usize;
        let mut total_bytes = 0u64;
        let mut fp_items = Vec::with_capacity(collected.entries.len());

        for entry in collected.entries {
            let sensitivity = scanner.scan_entry(&entry.canonical_path, entry.bytes.as_deref());
            if !matches!(sensitivity, SensitivityClass::Clean) {
                scan_hit_count += 1;
            }
            let (size, digest) = match &entry.kind {
                EntryKind::Regular => {
                    let raw = entry.bytes.as_deref().unwrap_or(&[]);
                    total_bytes = total_bytes.saturating_add(raw.len() as u64);
                    (raw.len() as u64, Some(sha256_bytes(raw)))
                }
                EntryKind::Symlink { target } => (target.len() as u64, None),
            };
            fp_items.push((
                entry.canonical_path.case_fold_key(),
                entry.kind.clone(),
                digest,
            ));
            entries.push(ExportEntry {
                path: entry.canonical_path,
                meta: EntryMeta {
                    size,
                    mode: entry.mode,
                    mtime_unix: entry.mtime_unix,
                    kind: entry.kind,
                    digest,
                },
                sensitivity,
            });
        }

        let live_fp = compute_live_fingerprint(&fp_items);
        let snapshot_id = if let Some(ref manifest) = latest_manifest {
            let snap_fp_items: Vec<(CaseFoldKey, EntryKind, Option<BlobDigest>)> = manifest
                .entries
                .iter()
                .map(|e| (e.path.case_fold_key(), e.to_entry_kind(), e.digest))
                .collect();
            if compute_live_fingerprint(&snap_fp_items) == live_fp {
                manifest.snapshot_id.clone()
            } else {
                bak_cas::compute_snapshot_id(now_unix, live_fp.as_bytes())?
            }
        } else {
            bak_cas::compute_snapshot_id(now_unix, live_fp.as_bytes())?
        };

        return Ok(PreparedExport {
            snapshot_id,
            entries,
            scan_hit_count,
            total_bytes,
        });
    }

    if let (Some(store), Some(manifest)) = (store_opt.as_ref(), latest_manifest.as_ref()) {
        return load_export_from_manifest(ctx, store, manifest, scanner);
    }

    Err(CliError::env_missing(
        "export: no snapshot available to export",
        Some("run `bak snap` after adding agent configs".to_owned()),
    ))
}

fn load_export_from_manifest(
    ctx: &AppContext,
    store: &FlatCasStore,
    manifest: &bak_cas::StoredManifest,
    scanner: &LightweightScanner,
) -> Result<PreparedExport, CliError> {
    let mut entries = Vec::with_capacity(manifest.entries.len());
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
        entries.push(ExportEntry {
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

    Ok(PreparedExport {
        snapshot_id: manifest.snapshot_id.clone(),
        entries,
        scan_hit_count,
        total_bytes,
    })
}

enum SealedExportPlan {
    Excluded(ExportPlan<bak_core::SecretsExcluded, bak_core::Sealed>),
    Included(ExportPlan<bak_core::SecretsIncluded, bak_core::Sealed>),
}

impl SealedExportPlan {
    fn into_sealed_payload(self) -> bak_core::SealedExportPayload {
        match self {
            Self::Excluded(plan) => plan.into_sealed_payload(),
            Self::Included(plan) => plan.into_sealed_payload(),
        }
    }
}

fn seal_export_plan(
    prepared: &PreparedExport,
    spec: EncryptionSpec,
    include_creds: bool,
    input: &ExportInput,
) -> Result<SealedExportPlan, CliError> {
    let base_plan = ExportPlan::new_excluding_credentials(
        prepared.snapshot_id.clone(),
        prepared.entries.clone(),
    );
    if include_creds {
        let ack = CredentialExportAck::from_explicit_flags(
            input.include_credentials,
            input.confirm_credentials,
        )
        .map_err(|err| CliError::from(bak_core::CoreError::Export(err)))?;
        Ok(SealedExportPlan::Included(
            base_plan
                .include_credentials(ack, prepared.entries.clone())
                .seal_with(spec),
        ))
    } else {
        Ok(SealedExportPlan::Excluded(base_plan.seal_with(spec)))
    }
}

struct StageFilesGuard<'a> {
    fs: &'a OsFs,
    root: &'a bak_core::VerifiedRoot,
    rels: Vec<CanonicalRelPath>,
}

impl Drop for StageFilesGuard<'_> {
    fn drop(&mut self) {
        for rel in &self.rels {
            let _ = self.fs.remove_file(self.root, rel);
        }
    }
}

pub(crate) fn format_immutable_bundle_filename(
    snapshot_id: &SnapshotId,
    now_unix: i64,
) -> Result<String, CliError> {
    let ts = bak_cas::format_utc_timestamp(now_unix)?;
    Ok(format!("bak-{}-{ts}.bakbundle.age", snapshot_id.as_str()))
}

fn resolve_export_destination<F: SafeFs>(
    fs: &F,
    input: &ExportInput,
    snapshot_id: &SnapshotId,
    now_unix: i64,
) -> Result<(bak_core::VerifiedRoot, CanonicalRelPath, Option<String>), CliError> {
    if let Some(ref to_dir) = input.to {
        let filename = format_immutable_bundle_filename(snapshot_id, now_unix)?;
        let out_root = AppContext::ensure_verified_dir(to_dir, "export destination")?;
        let bundle_rel = CanonicalRelPath::parse(&filename)
            .map_err(|err| CliError::validation(format!("export filename: {err}")))?;
        let sidecar_rel = CanonicalRelPath::parse(&format!("{filename}.sha256"))
            .map_err(|err| CliError::validation(format!("export checksum sidecar: {err}")))?;
        match fs.metadata(&out_root, &bundle_rel) {
            Err(FsError::NotFound) => {}
            Ok(_) => {
                return Err(CliError::validation_with_hint(
                    "export destination: immutable bundle file already exists",
                    "wait one second or choose another directory so existing backups are never overwritten",
                ));
            }
            Err(err) => return Err(CliError::from(err)),
        }
        match fs.metadata(&out_root, &sidecar_rel) {
            Err(FsError::NotFound) => {}
            Ok(_) => {
                return Err(CliError::validation(
                    "export destination: checksum sidecar file already exists",
                ));
            }
            Err(err) => return Err(CliError::from(err)),
        }
        return Ok((out_root, bundle_rel, Some(filename)));
    }
    let out_path = input.out.as_deref().ok_or_else(|| {
        CliError::validation("export: either --out <file> or --to <dir> is required")
    })?;
    let (out_root, out_rel) = verify_file_location(out_path, true)?;
    Ok((out_root, out_rel, None))
}

fn finish_export_dry_run(
    input: &ExportInput,
    prepared: &PreparedExport,
    include_creds: bool,
    now_unix: i64,
    early_spec: Option<EncryptionSpec>,
) -> Result<UseCaseOutput<ExportOutcome>, CliError> {
    if input.plain_dir {
        let proof = CleanScanProof::from_zero_hits(prepared.scan_hit_count)
            .map_err(|err| CliError::from(bak_core::CoreError::Export(err)))?;
        let plan = ExportPlan::new_excluding_credentials(
            prepared.snapshot_id.clone(),
            prepared.entries.clone(),
        );
        let skipped = plan.skipped_credentials().len() as u64;
        let entry_count = plan.into_plain_dir_plan(proof).len() as u64;
        return Ok(UseCaseOutput::new(ExportOutcome {
            mode: "plain-dir",
            snapshot_id: prepared.snapshot_id.as_str().to_owned(),
            dry_run: true,
            entry_count,
            plaintext_bytes: prepared.total_bytes,
            ciphertext_bytes: None,
            contains_credentials: false,
            skipped_credential_count: skipped,
            bundle_filename: None,
            bundle_sha256: None,
            checksum_file_written: None,
        }));
    }

    let spec = match early_spec {
        Some(spec) => spec,
        None => read_encryption_spec(input)?,
    };
    let sealed_meta = seal_export_plan(prepared, spec, include_creds, input)?.into_sealed_payload();

    let (bundle_filename, checksum_file_written) = if input.to.is_some() {
        (
            Some(format_immutable_bundle_filename(
                &prepared.snapshot_id,
                now_unix,
            )?),
            Some(false),
        )
    } else {
        (None, None)
    };

    let mut warnings = Vec::new();
    if sealed_meta.contains_credentials {
        warnings.push("exported bundle contains credentials (encrypted with age)".to_owned());
    }

    Ok(UseCaseOutput::with_warnings(
        ExportOutcome {
            mode: "age",
            snapshot_id: prepared.snapshot_id.as_str().to_owned(),
            dry_run: true,
            entry_count: sealed_meta.entries.len() as u64,
            plaintext_bytes: prepared.total_bytes,
            ciphertext_bytes: None,
            contains_credentials: sealed_meta.contains_credentials,
            skipped_credential_count: sealed_meta.skipped_credentials.len() as u64,
            bundle_filename,
            bundle_sha256: None,
            checksum_file_written,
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
pub(crate) fn use_case_import(
    ctx: &AppContext,
    input: &ImportInput,
    cipher: &impl BundleCipher,
    now_fn: impl FnOnce() -> i64,
) -> Result<UseCaseOutput<ImportOutcome>, CliError> {
    let config = ctx.load_config_readonly()?;
    let filtered_agents = validate_import_agents(&input.agents)?;
    let spec = read_decryption_spec(input)?;
    let (in_root, in_rel) = verify_file_location(&input.path, false)?;
    let imported = import_encrypted_bundle(
        &ctx.fs,
        &in_root,
        &in_rel,
        cipher,
        &spec,
        &ImportLimits::default(),
        input.include_credentials,
    )?;
    // Sample wall clock after blocking passphrase stdin and decryption so the
    // minted confirmation token gets its full TTL.
    let now_unix = now_fn();

    let selected_entries = if let Some(ref slugs) = filtered_agents {
        imported
            .entries
            .into_iter()
            .filter(|staged| {
                agent_for_canonical_path(&ctx.paths, &ctx.env_overrides, &staged.entry.path)
                    .is_some_and(|agent| slugs.iter().any(|s| s == agent))
            })
            .collect::<Vec<_>>()
    } else {
        imported.entries
    };
    if filtered_agents.is_some() && selected_entries.is_empty() {
        return Err(CliError::validation_with_hint(
            "import: no bundle entries matched requested --agent filter",
            "omit --agent to preview all entries in the bundle",
        ));
    }
    let selected_paths: Vec<String> = if filtered_agents.is_some() {
        let mut paths: Vec<String> = selected_entries
            .iter()
            .map(|e| e.entry.path.as_str().to_owned())
            .collect();
        paths.sort();
        paths
    } else {
        Vec::new()
    };

    let target_platform = platform_str(ctx.paths.platform).to_owned();
    let source_platform = imported.source_platform;

    let store = ctx.ensure_store()?;
    let mut live_fp_items = Vec::with_capacity(selected_entries.len());
    let mut live_states = Vec::with_capacity(selected_entries.len());
    let mut bundle_fp_items = Vec::with_capacity(selected_entries.len());
    let mut preview_files = Vec::with_capacity(selected_entries.len());
    let mut symlink_warnings = Vec::new();
    let mut external_override_target = false;
    let mut foreign_path_hits = 0usize;

    for staged in &selected_entries {
        if let Some(ref raw) = staged.payload {
            foreign_path_hits =
                foreign_path_hits.saturating_add(count_foreign_home_refs(raw, ctx.paths.platform));
        }
        if let EntryKind::Symlink { ref target } = staged.entry.meta.kind {
            if !is_safe_symlink_target(&ctx.paths, &ctx.env_overrides, &staged.entry.path, target) {
                symlink_warnings.push(format!(
                    "symlink '{}' has non-relative or root-escaping target and will be skipped (existing entry preserved)",
                    staged.entry.path.as_str()
                ));
            } else if config.symlink_policy == SymlinkPolicy::Skip {
                symlink_warnings.push(format!(
                    "symlink '{}' will be skipped (symlink_policy=skip; existing entry preserved)",
                    staged.entry.path.as_str()
                ));
            }
        }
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
        let mapped_target =
            placeholder_target_for_path(&ctx.paths, &ctx.env_overrides, &staged.entry.path);
        if mapped_target.is_none() {
            external_override_target = true;
        }
        preview_files.push(ImportFileOutcome {
            path: staged.entry.path.as_str().to_owned(),
            action,
            is_credential,
            mapped_target,
        });
        live_states.push((staged.entry.path.clone(), state));
    }

    let live_fp = compute_live_fingerprint(&live_fp_items);
    let bundle_fp = compute_live_fingerprint(&bundle_fp_items);
    let mut warnings = Vec::new();
    if let Some(ref src) = source_platform
        && src != &target_platform
    {
        warnings.push(format!(
            "cross-OS import remap: {src} -> {target_platform} (using {{{{HOME}}}}/{{{{CONFIG}}}}/{{{{DATA}}}} placeholders)"
        ));
    }
    if external_override_target {
        warnings.push(
            "some entries target an overridden harness directory outside HOME/CONFIG/DATA (path omitted)"
                .to_owned(),
        );
    }
    if foreign_path_hits > 0 {
        warnings.push(format!(
            "detected {foreign_path_hits} foreign home-path reference(s) inside file contents (not auto-rewritten)"
        ));
    }
    if imported.contains_credentials {
        let names: Vec<&str> = selected_entries
            .iter()
            .filter(|e| !matches!(classify_path(&e.entry.path, &[]), SensitivityClass::Clean))
            .map(|e| e.entry.path.as_str())
            .collect();
        if !names.is_empty() {
            warnings.push(format!(
                "bundle includes credential files: {}",
                names.join(", ")
            ));
        }
    }

    if input.dry_run || input.confirm_token.is_none() {
        warnings.extend(symlink_warnings);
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
                paths: selected_paths,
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
        return Ok(UseCaseOutput::with_warnings(
            ImportOutcome {
                phase: RestorePhaseOutcome::Preview,
                target_snapshot_id: imported.snapshot_id.as_str().to_owned(),
                confirm_token: Some(token_str),
                expires_at: Some(expires_at),
                safety_snapshot_id: None,
                restored_count: 0,
                skipped_credential_count: imported.skipped_credentials.len() as u64,
                files: preview_files,
                warnings,
                source_platform,
                target_platform: Some(target_platform),
                filtered_agents,
            },
            env_warnings,
        ));
    }

    let provided = input.confirm_token.as_deref().unwrap_or_default();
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
        || record.paths != selected_paths
    {
        return Err(CliError::token_expired(
            "import: confirmation token does not match bundle contents or agent filter",
        ));
    }
    let stored_live_fp = parse_digest_hex(&record.live_fingerprint_hex)?;
    if stored_live_fp != live_fp {
        return Err(CliError::drift_conflict(
            "import: live config changed after preview",
        ));
    }

    let filtered_plan = if filtered_agents.is_some() {
        let targets: Vec<RestoreTarget> = selected_entries
            .iter()
            .map(|e| RestoreTarget {
                path: e.entry.path.clone(),
                kind: e.entry.meta.kind.clone(),
                digest: e.entry.meta.digest,
                mode: e.entry.meta.mode,
            })
            .collect();
        RestorePlan::new(imported.snapshot_id.clone(), targets)
            .map_err(|err| CliError::from(bak_core::CoreError::Restore(err)))?
    } else {
        imported.restore_plan
    };

    let _lock = acquire_store_lock(&store, ctx.fs)?;
    let (safety_id, covered_keys, rollback) = capture_safety_snapshot_multi(
        ctx,
        &store,
        live_states,
        now_unix,
        input.include_credentials,
    )?;
    let token = RestoreToken::new(
        provided.strip_prefix("ctok_").unwrap_or_default(),
        record.expires_at_unix,
        stored_live_fp,
    )
    .map_err(|err| CliError::token_expired(err.to_string()))?;

    let confirmed = filtered_plan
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
        selected_entries.into_iter().map(|e| e.payload).collect();
    let (applied_count, skipped_symlink_warnings) = apply_targets_with_rollback(
        ctx,
        &store,
        &targets,
        &payloads,
        &rollback,
        ApplyPolicy {
            symlink_policy: config.symlink_policy,
            include_credentials: input.include_credentials,
        },
    )?;
    consume_pending_token(&store, ctx.fs, provided, now_unix)?;
    warnings.extend(skipped_symlink_warnings);

    Ok(UseCaseOutput::with_warnings(
        ImportOutcome {
            phase: RestorePhaseOutcome::Applied,
            target_snapshot_id: imported.snapshot_id.as_str().to_owned(),
            confirm_token: None,
            expires_at: None,
            safety_snapshot_id: Some(safety_id.as_str().to_owned()),
            restored_count: applied_count as u64,
            skipped_credential_count: imported.skipped_credentials.len() as u64,
            files: preview_files,
            warnings: warnings.clone(),
            source_platform,
            target_platform: Some(target_platform),
            filtered_agents,
        },
        warnings,
    ))
}

const fn platform_str(platform: OsPlatform) -> &'static str {
    match platform {
        OsPlatform::Linux => "linux",
        OsPlatform::MacOs => "macos",
        OsPlatform::Windows => "windows",
    }
}

fn validate_import_agents(raw: &[String]) -> Result<Option<Vec<String>>, CliError> {
    if raw.is_empty() {
        return Ok(None);
    }
    let mut normalized = Vec::with_capacity(raw.len());
    for slug in raw {
        let lower = slug.trim().to_ascii_lowercase();
        if !HARNESS_SPECS.iter().any(|spec| spec.id == lower) {
            return Err(CliError::validation_with_hint(
                format!("import --agent: unknown agent slug '{lower}'"),
                "use a supported harness id such as claude, opencode, codex, or gemini",
            ));
        }
        if !normalized.iter().any(|existing| existing == &lower) {
            normalized.push(lower);
        }
    }
    normalized.sort();
    Ok(Some(normalized))
}

fn count_foreign_home_refs(bytes: &[u8], target_platform: OsPlatform) -> usize {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return 0;
    };
    let patterns: &[&str] = match target_platform {
        OsPlatform::Linux => &["/Users/", "C:\\Users\\", "C:/Users/"],
        OsPlatform::MacOs => &["/home/", "C:\\Users\\", "C:/Users/"],
        OsPlatform::Windows => &["/home/", "/Users/"],
    };
    patterns.iter().map(|pat| text.matches(pat).count()).sum()
}

/// Executes `bak doctor` (strictly read-only — never creates store dirs or mutates v1).
///
fn validate_export_policy(config: &AppConfig, args: &ExportInput) -> Result<(), CliError> {
    if args.out.is_some() && args.to.is_some() {
        return Err(CliError::validation(
            "export: specify only one of --out or --to",
        ));
    }
    if args.out.is_none() && args.to.is_none() {
        return Err(CliError::validation(
            "export: specify --out <file> or --to <dir>",
        ));
    }
    if args.to.is_some() && args.plain_dir {
        return Err(CliError::encryption_required(
            "export --to: mandatory age encryption is required (plain-dir is forbidden)",
            Some(
                "remove --plain-dir and pass --recipient <age1pq1...> or --passphrase-stdin"
                    .to_owned(),
            ),
        ));
    }
    if args.plain_dir {
        if config.include_credentials {
            return Err(CliError::encryption_required(
                "export plain dir: forbidden while include_credentials is enabled in config",
                Some("export encrypted with --recipient, --passphrase-stdin, or --passphrase-prompt, or disable include_credentials".to_owned()),
            ));
        }
        if args.include_credentials || args.confirm_credentials {
            return Err(CliError::encryption_required(
                "export plain dir: credentials require age encryption",
                Some(
                    "replace --plain-dir with --recipient <age1pq1...>, --passphrase-stdin, or --passphrase-prompt"
                        .to_owned(),
                ),
            ));
        }
        if args.recipient.is_some() || args.passphrase_stdin || args.passphrase_prompt {
            return Err(CliError::validation_with_hint(
                "export: --plain-dir cannot be combined with encryption flags",
                "remove --plain-dir to encrypt, or remove encryption flags for a clean plain-dir export",
            ));
        }
        return Ok(());
    }

    let enc_modes = usize::from(args.recipient.is_some())
        + usize::from(args.passphrase_stdin)
        + usize::from(args.passphrase_prompt);
    if enc_modes > 1 {
        return Err(CliError::validation_with_hint(
            "export: specify only one of --recipient, --passphrase-stdin, or --passphrase-prompt",
            "pass exactly one encryption flag",
        ));
    }
    if enc_modes == 0 {
        return Err(CliError::encryption_required(
            "export: age encryption is required unless --plain-dir is used on a clean store",
            Some(
                "pass --recipient <age1pq1...>, --passphrase-stdin, or --passphrase-prompt"
                    .to_owned(),
            ),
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

fn read_encryption_spec(args: &ExportInput) -> Result<EncryptionSpec, CliError> {
    if let Some(ref recipient) = args.recipient {
        return Ok(EncryptionSpec::Recipient(recipient.trim().to_owned()));
    }
    if args.passphrase_prompt {
        let mut pass = bak_os::confirm_passphrase("Enter passphrase: ", "Confirm passphrase: ")?;
        return Ok(EncryptionSpec::Passphrase(SecretBytes::new(
            std::mem::take(&mut *pass),
        )));
    }
    if args.passphrase_stdin {
        let pass = read_passphrase_stdin()?;
        return Ok(EncryptionSpec::Passphrase(pass));
    }
    Err(CliError::encryption_required(
        "export: missing encryption method",
        Some(
            "pass --recipient <age1pq1...>, --passphrase-stdin, or --passphrase-prompt".to_owned(),
        ),
    ))
}

fn read_decryption_spec(args: &ImportInput) -> Result<DecryptionSpec, CliError> {
    let auth_modes = usize::from(args.identity.is_some())
        + usize::from(args.passphrase_stdin)
        + usize::from(args.passphrase_prompt);
    if auth_modes > 1 {
        return Err(CliError::validation_with_hint(
            "import: specify only one of --identity, --passphrase-stdin, or --passphrase-prompt",
            "pass exactly one decryption flag",
        ));
    }
    if let Some(ref identity_path) = args.identity {
        let (root, rel) = verify_file_location(identity_path, false)?;
        let bytes = ctx_read_secret_file(&root, &rel)?;
        return Ok(DecryptionSpec::Identity(bytes));
    }
    if args.passphrase_prompt {
        let mut pass = bak_os::prompt_passphrase("Enter passphrase: ")?;
        return Ok(DecryptionSpec::Passphrase(SecretBytes::new(
            std::mem::take(&mut *pass),
        )));
    }
    if args.passphrase_stdin {
        let pass = read_passphrase_stdin()?;
        return Ok(DecryptionSpec::Passphrase(pass));
    }
    Err(CliError::validation_with_hint(
        "import: specify --identity <file>, --passphrase-stdin, or --passphrase-prompt",
        "pass --identity <age-secret-key-file>, --passphrase-stdin, or --passphrase-prompt to decrypt the bundle",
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
    let root = if create_parent && !parent.exists() {
        AppContext::ensure_verified_dir(parent, "create output parent directory")?
    } else {
        AppContext::verify_existing_dir(parent)?
    };
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| CliError::validation("file path must end in a valid utf-8 file name"))?;
    let rel = CanonicalRelPath::parse(name)
        .map_err(|err| CliError::validation(format!("file name: {err}")))?;
    Ok((root, rel))
}
