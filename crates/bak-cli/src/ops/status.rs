//! Status, snapshot capture, pagination list, and scheduler/store health helpers.

use super::{
    LastSnapshotOutcome, ListInput, ListOutcome, MAX_LIST_LIMIT, SchedulerBackendOutcome,
    SchedulerStatusOutcome, SecurityStatusOutcome, SnapInput, SnapOutcome, SnapshotSummaryOutcome,
    StatusOutcome, StatusStateOutcome, UseCaseOutput, acquire_store_lock, interval_to_seconds,
    scheduler_outcome_to_wire, validate_label,
};
use std::collections::{BTreeMap, BTreeSet, HashSet};

use bak_cas::{
    FlatCasStore, SnapshotInputEntry, SnapshotOutcome, SnapshotRequest, create_snapshot,
    format_rfc3339_utc, sha256_bytes,
};
use bak_core::{
    AppConfig, BlobDigest, CanonicalRelPath, CaseFoldKey, EntryKind, SafeFs, ScheduleStatus,
    Scheduler, SnapshotReason,
};
use bak_os::NativeScheduler;

use crate::app::{AppContext, SchedulerMeta};
use crate::collect::{agent_for_path, collect_authored_entries, detect_tracked_agents};
use crate::wire::{
    CliError, DoctorCheckWire, SchedulerWire, WireCheckStatus, WireSchedulerBackend,
};

///
/// # Errors
///
/// Returns [`CliError`] if config loading, store inspection, or live comparison fails.
pub(crate) fn use_case_status(
    ctx: &AppContext,
    now_unix: i64,
) -> Result<UseCaseOutput<StatusOutcome>, CliError> {
    let config = ctx.load_config_readonly()?;
    let tracked_agents = detect_tracked_agents(&ctx.paths, &ctx.env_overrides);
    let mut warnings = Vec::new();
    if let Some(w) = AppContext::credential_warning_at(&config, now_unix) {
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

    let (state, drifted_count, last_snapshot) =
        if let (Some(store), Some(ref manifest)) = (store_opt.as_ref(), latest_manifest) {
            let collected = collect_authored_entries(ctx, &config, None)?;
            let drifts = count_drifted_entries(&config, manifest, &collected.entries);
            let dedup_bytes = compute_manifest_dedup_bytes(ctx, store, manifest);
            let last = LastSnapshotOutcome {
                id: manifest.snapshot_id.as_str().to_owned(),
                created_at: format_rfc3339_utc(manifest.created_at_unix)?,
                reason: manifest.reason,
                file_count: manifest.entries.len() as u64,
                dedup_bytes,
                contains_credentials: manifest.contains_credentials,
            };
            let state = if drifts > 0 {
                StatusStateOutcome::Drifted
            } else {
                StatusStateOutcome::Clean
            };
            (state, drifts as u64, Some(last))
        } else {
            (StatusStateOutcome::Uninitialized, 0, None)
        };

    let scheduler = inspect_scheduler_outcome(ctx, now_unix, &mut warnings);
    let security = SecurityStatusOutcome {
        include_credentials: config.include_credentials,
        include_credentials_enabled_at: AppContext::format_enabled_at_unix(&config, now_unix),
        store_mode: ctx.store_mode(),
    };

    Ok(UseCaseOutput::with_warnings(
        StatusOutcome {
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

/// Executes the delivery-agnostic snapshot creation use case.
///
/// # Errors
///
/// Returns [`CliError`] on invalid label, lock busy, policy failure, or CAS I/O error.
pub(crate) fn use_case_snap(
    ctx: &AppContext,
    input: &SnapInput,
    now_unix: i64,
) -> Result<UseCaseOutput<SnapOutcome>, CliError> {
    let label = validate_label(input.label.as_deref())?;
    let reason = input.reason;
    let config = ctx.load_config_readonly()?;
    let store = ctx.ensure_store()?;
    let _lock = acquire_store_lock(&store, ctx.fs)?;

    let collected = collect_authored_entries(ctx, &config, None)?;
    let skipped = (
        collected.skipped_policy,
        collected.skipped_omarchy_symlinks,
        collected.skipped_oversized,
    );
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
            if_changed: input.if_changed,
            config: &config,
            entries: inputs,
        },
    )?;

    // Record heartbeat on every scheduled run, including quiet `--if-changed` runs.
    if reason == SnapshotReason::Scheduled {
        let mut meta = ctx.read_scheduler_meta().unwrap_or(SchedulerMeta {
            interval_seconds: None,
            last_run_unix: None,
        });
        meta.last_run_unix = Some(now_unix);
        let _ = ctx.write_scheduler_meta(&meta);
    }

    build_snap_outcome(ctx, &store, &config, reason, &outcome, &skipped, now_unix)
}

fn build_snap_outcome(
    ctx: &AppContext,
    store: &FlatCasStore,
    config: &AppConfig,
    reason: SnapshotReason,
    outcome: &SnapshotOutcome,
    skipped: &(usize, usize, Vec<String>),
    now_unix: i64,
) -> Result<UseCaseOutput<SnapOutcome>, CliError> {
    let (skipped_policy, skipped_omarchy, skipped_oversized) = skipped;
    let mut warnings = Vec::new();
    if let Some(w) = AppContext::credential_warning_at(config, now_unix) {
        warnings.push(w);
    }
    for path in skipped_oversized.iter().take(5) {
        warnings.push(format!("skipped oversized file (>10 MiB): {path}"));
    }
    if skipped_oversized.len() > 5 {
        warnings.push(format!(
            "skipped {} additional oversized file(s) (>10 MiB)",
            skipped_oversized.len() - 5
        ));
    }

    let (snapshot_id, contains_credentials) = if let Some(ref id) = outcome.snapshot_id {
        let has_creds = store
            .get_manifest(&ctx.fs, id)
            .is_ok_and(|m| m.contains_credentials);
        (Some(id.as_str().to_owned()), has_creds)
    } else {
        let latest = store
            .list_manifests(&ctx.fs, 1, None)?
            .manifests
            .into_iter()
            .next();
        match latest {
            Some(m) => (
                Some(m.snapshot_id.as_str().to_owned()),
                m.contains_credentials,
            ),
            None => (None, false),
        }
    };

    let skipped_count = outcome
        .skipped_credentials
        .saturating_add(outcome.skipped_always_excluded)
        .saturating_add(outcome.skipped_debounced)
        .saturating_add(*skipped_policy)
        .saturating_add(*skipped_omarchy)
        .saturating_add(skipped_oversized.len()) as u64;

    Ok(UseCaseOutput::with_warnings(
        SnapOutcome {
            created: outcome.created,
            reason,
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

/// Executes the delivery-agnostic bounded snapshot listing query (strictly read-only).
///
/// # Errors
///
/// Returns [`CliError`] on invalid `limit`, invalid `cursor`, or manifest read error.
pub(crate) fn use_case_list(
    ctx: &AppContext,
    input: &ListInput,
) -> Result<UseCaseOutput<ListOutcome>, CliError> {
    if input.limit == 0 || input.limit > MAX_LIST_LIMIT {
        return Err(CliError::validation(format!(
            "list snapshots: limit must be between 1 and {MAX_LIST_LIMIT}"
        )));
    }
    let Some(store) = ctx.open_store_readonly()? else {
        return Ok(UseCaseOutput::new(ListOutcome {
            limit: input.limit,
            next_cursor: None,
            snapshots: Vec::new(),
        }));
    };

    let target_len = input.limit as usize;
    let mut cursor = input.cursor.clone();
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
            if let Some(ref want_agent) = input.agent
                && !agents.iter().any(|a| a == want_agent)
            {
                continue;
            }
            if snapshots.len() == target_len {
                next_cursor = snapshots
                    .last()
                    .map(|s: &SnapshotSummaryOutcome| s.id.clone());
                return Ok(UseCaseOutput::new(ListOutcome {
                    limit: input.limit,
                    next_cursor,
                    snapshots,
                }));
            }
            let dedup_bytes = compute_manifest_dedup_bytes(ctx, &store, &manifest);
            snapshots.push(SnapshotSummaryOutcome {
                id: manifest.snapshot_id.as_str().to_owned(),
                created_at: format_rfc3339_utc(manifest.created_at_unix)?,
                reason: manifest.reason,
                label: manifest.label,
                agents,
                file_count: manifest.entries.len() as u64,
                dedup_bytes,
                contains_credentials: manifest.contains_credentials,
                contains_rotating_auth: manifest.contains_rotating_auth,
            });
        }
        match page.next_cursor {
            Some(next) if page_len > 0 && input.agent.is_some() && snapshots.len() < target_len => {
                cursor = Some(next);
            }
            other => {
                next_cursor = other;
                break;
            }
        }
    }

    Ok(UseCaseOutput::new(ListOutcome {
        limit: input.limit,
        next_cursor,
        snapshots,
    }))
}

pub(crate) fn count_drifted_entries(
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

pub(crate) fn compute_manifest_dedup_bytes(
    ctx: &AppContext,
    store: &FlatCasStore,
    manifest: &bak_cas::StoredManifest,
) -> u64 {
    let mut seen = HashSet::new();
    let mut total = 0u64;
    for entry in &manifest.entries {
        let Some(digest) = entry.digest else {
            continue;
        };
        if !seen.insert(digest) {
            continue;
        }
        let hex = digest.to_hex();
        let rel_str = format!("blobs/sha256/{}/{hex}.gz", &hex[..2]);
        if let Ok(rel) = CanonicalRelPath::parse(&rel_str)
            && let Ok(meta) = ctx.fs.metadata(store.root(), &rel)
        {
            total = total.saturating_add(meta.size);
        }
    }
    total
}

pub(crate) fn build_store_permissions_check(
    exists: bool,
    mode: &str,
    warnings: &mut Vec<String>,
) -> DoctorCheckWire {
    if !exists {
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
    } else if mode == "dacl-present-unverified" {
        let msg = "snapshot store directory DACL is unprotected or grants broader access than the current user SID (dacl-present-unverified)".to_owned();
        warnings.push(msg.clone());
        DoctorCheckWire {
            id: "store-permissions".to_owned(),
            status: WireCheckStatus::Warn,
            message: msg,
            hint: Some(
                "restrict store directory ACLs with `icacls` so only your user SID has access with inheritance disabled"
                    .to_owned(),
            ),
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
    }
}

fn inspect_scheduler_outcome(
    ctx: &AppContext,
    now_unix: i64,
    warnings: &mut Vec<String>,
) -> SchedulerStatusOutcome {
    let backend = match ctx.scheduler_backend() {
        WireSchedulerBackend::SystemdUser => SchedulerBackendOutcome::SystemdUser,
        WireSchedulerBackend::Launchd => SchedulerBackendOutcome::Launchd,
        WireSchedulerBackend::TaskScheduler => SchedulerBackendOutcome::TaskScheduler,
        WireSchedulerBackend::None => SchedulerBackendOutcome::None,
    };
    let Ok(slug) = bak_core::ProfileSlug::parse("default") else {
        return SchedulerStatusOutcome {
            installed: false,
            backend: SchedulerBackendOutcome::None,
            interval_seconds: None,
            last_run_at: None,
            stale: false,
        };
    };
    let scheduler = NativeScheduler::for_paths(&ctx.paths);
    let status = scheduler.status(&slug).unwrap_or(ScheduleStatus::Unknown);
    let meta = ctx.read_scheduler_meta();
    build_scheduler_outcome(status, backend, meta.as_ref(), now_unix, warnings)
}

pub(crate) fn build_scheduler_doctor_check(
    sched: &SchedulerWire,
    sched_disabled: bool,
) -> DoctorCheckWire {
    if !sched.installed {
        DoctorCheckWire {
            id: "scheduler-heartbeat".to_owned(),
            status: WireCheckStatus::Skip,
            message: "native background scheduler is not installed".to_owned(),
            hint: Some(
                "run `bak schedule install --interval 15m` to enable automatic snapshots"
                    .to_owned(),
            ),
        }
    } else if sched_disabled {
        DoctorCheckWire {
            id: "scheduler-heartbeat".to_owned(),
            status: WireCheckStatus::Warn,
            message: "native scheduler is installed but disabled".to_owned(),
            hint: Some(
                "run `bak schedule install` or enable the scheduler unit to resume automatic snapshots"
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
    }
}

pub(crate) fn inspect_scheduler_wire(
    ctx: &AppContext,
    now_unix: i64,
    warnings: &mut Vec<String>,
) -> SchedulerWire {
    scheduler_outcome_to_wire(inspect_scheduler_outcome(ctx, now_unix, warnings))
}

pub(crate) fn build_scheduler_outcome(
    status: ScheduleStatus,
    backend: SchedulerBackendOutcome,
    meta: Option<&SchedulerMeta>,
    now_unix: i64,
    warnings: &mut Vec<String>,
) -> SchedulerStatusOutcome {
    let (installed, enabled, interval_seconds) = match status {
        ScheduleStatus::Installed { enabled, interval } => (
            true,
            enabled,
            interval
                .map(interval_to_seconds)
                .or_else(|| meta.and_then(|m| m.interval_seconds)),
        ),
        ScheduleStatus::NotInstalled | ScheduleStatus::Unknown => (false, false, None),
    };

    let last_run_unix = meta.and_then(|m| m.last_run_unix);
    let last_run_at = last_run_unix.and_then(|ts| format_rfc3339_utc(ts).ok());
    let stale = if installed && enabled {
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
    if installed && !enabled {
        warnings.push("scheduler is installed but disabled".to_owned());
    }
    if stale {
        warnings.push("scheduler heartbeat is overdue".to_owned());
    }

    SchedulerStatusOutcome {
        installed,
        backend: if installed {
            backend
        } else {
            SchedulerBackendOutcome::None
        },
        interval_seconds,
        last_run_at,
        stale,
    }
}
