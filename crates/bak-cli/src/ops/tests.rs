use super::restore::{
    ApplyPolicy, RollbackEntry, apply_targets_with_fs, apply_targets_with_rollback,
    write_regular_with_fs,
};
use super::status::{
    build_scheduler_doctor_check, build_scheduler_outcome, build_store_permissions_check,
};
use super::*;
use bak_cas::AgeCipher;

use bak_cas::sha256_bytes;
use bak_core::{
    CanonicalRelPath, EncryptionSpec, EntryKind, FsError, RestoreTarget, SafeFs, ScheduleInterval,
    ScheduleStatus, SnapshotId, SnapshotReason, SymlinkPolicy,
};
use bak_os::{EnvPaths, OsFs};
use zeroize::Zeroizing;

use crate::app::{AppContext, SchedulerMeta};
use crate::wire::ErrorCode;

use std::fs;

use bak_cas::{BUNDLE_FORMAT_VERSION, BUNDLE_MAGIC};
use tempfile::TempDir;

fn test_ctx(temp: &TempDir) -> AppContext {
    let root = temp.path();
    let home_dir = root.join("home");
    let config_root = root.join("config");
    let data_root = root.join("data");
    let state_root = root.join("state");
    fs::create_dir_all(&home_dir).unwrap();
    fs::create_dir_all(&config_root).unwrap();
    fs::create_dir_all(&data_root).unwrap();
    fs::create_dir_all(&state_root).unwrap();
    let config_file = config_root.join("bak/v2/config.toml");
    let store_dir = data_root.join("bak/v2/store");
    let state_dir = state_root.join("bak/v2");
    let v1_legacy_config_hint = config_root.join("bak/config.json");
    AppContext {
        paths: EnvPaths {
            platform: bak_core::OsPlatform::Linux,
            home_dir,
            config_root,
            data_root,
            state_root,
            config_file,
            store_dir,
            state_dir,
            v1_legacy_config_hint,
        },
        env_overrides: Vec::new(),
        fs: OsFs::new(),
    }
}

#[test]
fn build_scheduler_outcome_should_report_installed_independently_from_enabled() {
    let mut warnings = Vec::new();
    let outcome = build_scheduler_outcome(
        ScheduleStatus::Installed {
            enabled: false,
            interval: Some(ScheduleInterval::Minutes(15)),
        },
        SchedulerBackendOutcome::SystemdUser,
        None,
        1_700_000_000,
        &mut warnings,
    );
    assert!(outcome.installed);
    assert_eq!(outcome.backend, SchedulerBackendOutcome::SystemdUser);
    assert_eq!(outcome.interval_seconds, Some(900));
    assert!(!outcome.stale);
    assert!(warnings.iter().any(|w| w.contains("disabled")));
}

#[test]
fn quiet_scheduled_snap_should_update_heartbeat_and_clear_stale() {
    let temp = TempDir::new().unwrap();
    let ctx = test_ctx(&temp);
    let opencode_dir = ctx.paths.config_root.join("opencode");
    fs::create_dir_all(&opencode_dir).unwrap();
    fs::write(opencode_dir.join("opencode.json"), r#"{"theme":"nord"}"#).unwrap();

    let now = AppContext::now_unix();
    let first = use_case_snap(
        &ctx,
        &SnapInput {
            label: None,
            reason: SnapshotReason::Scheduled,
            if_changed: true,
        },
        now - 3600,
    )
    .unwrap();
    assert!(first.data.created);

    let stale_ts = now - 3600;
    ctx.write_scheduler_meta(&SchedulerMeta {
        interval_seconds: Some(900),
        last_run_unix: Some(stale_ts),
    })
    .unwrap();

    let mut before_warnings = Vec::new();
    let before = build_scheduler_outcome(
        ScheduleStatus::Installed {
            enabled: true,
            interval: Some(ScheduleInterval::Minutes(15)),
        },
        SchedulerBackendOutcome::SystemdUser,
        ctx.read_scheduler_meta().as_ref(),
        now,
        &mut before_warnings,
    );
    assert!(before.stale);
    assert!(
        before_warnings
            .iter()
            .any(|w| w.contains("scheduler heartbeat is overdue"))
    );
    let doctor_before = build_scheduler_doctor_check(&before, false);
    assert_eq!(doctor_before.status, DoctorCheckStatusOutcome::Warn);
    assert!(doctor_before.message.contains("heartbeat is overdue"));

    let second = use_case_snap(
        &ctx,
        &SnapInput {
            label: None,
            reason: SnapshotReason::Scheduled,
            if_changed: true,
        },
        now,
    )
    .unwrap();
    assert!(!second.data.created);
    assert_eq!(second.data.snapshot_id, first.data.snapshot_id);

    let meta_after = ctx.read_scheduler_meta().unwrap();
    assert_eq!(meta_after.interval_seconds, Some(900));
    assert!(
        meta_after.last_run_unix.is_some_and(|ts| ts >= now),
        "expected updated last_run_unix >= {now}, got {:?}",
        meta_after.last_run_unix
    );

    let mut after_warnings = Vec::new();
    let after = build_scheduler_outcome(
        ScheduleStatus::Installed {
            enabled: true,
            interval: Some(ScheduleInterval::Minutes(15)),
        },
        SchedulerBackendOutcome::SystemdUser,
        Some(&meta_after),
        AppContext::now_unix(),
        &mut after_warnings,
    );
    assert!(!after.stale);
    assert!(
        !after_warnings
            .iter()
            .any(|w| w.contains("scheduler heartbeat is overdue"))
    );
    let doctor_after = build_scheduler_doctor_check(&after, false);
    assert_eq!(doctor_after.status, DoctorCheckStatusOutcome::Pass);
    assert!(doctor_after.message.contains("healthy"));
}

#[test]
fn use_case_diff_should_block_show_secrets_when_non_interactive() {
    let temp = TempDir::new().unwrap();
    let ctx = test_ctx(&temp);
    let err = use_case_diff(
        &ctx,
        &DiffInput {
            from: None,
            to: DiffTargetInput::Live,
            path: None,
            stat_only: false,
            max_lines: 50,
            show_secrets: true,
            interactive_tty: false,
        },
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::CredentialPolicyBlocked);
}

#[test]
fn doctor_store_permissions_should_pass_for_user_sid_dacl() {
    let mut warnings = Vec::new();
    let check = build_store_permissions_check(true, "user-sid-dacl", &mut warnings);
    assert_eq!(check.status, DoctorCheckStatusOutcome::Pass);
    assert!(check.message.contains("user-sid-dacl"));
    assert!(check.hint.is_none());
    assert_eq!(warnings, Vec::<String>::new());
}

#[test]
fn doctor_store_permissions_should_warn_with_icacls_for_dacl_present_unverified() {
    let mut warnings = Vec::new();
    let check = build_store_permissions_check(true, "dacl-present-unverified", &mut warnings);
    assert_eq!(check.status, DoctorCheckStatusOutcome::Warn);
    assert!(check.message.contains("dacl-present-unverified"));
    assert!(
        check
            .hint
            .as_deref()
            .is_some_and(|h| h.contains("icacls") && !h.contains("chmod"))
    );
    assert_eq!(warnings.len(), 1);
}

#[test]
fn doctor_store_permissions_should_warn_for_unknown_mode() {
    let mut warnings = Vec::new();
    let check = build_store_permissions_check(true, "unknown", &mut warnings);
    assert_eq!(check.status, DoctorCheckStatusOutcome::Warn);
    assert!(check.message.contains("unknown"));
    assert_eq!(warnings.len(), 1);
}

#[test]
fn apply_targets_with_rollback_should_report_rollback_errors() {
    let temp = TempDir::new().unwrap();
    let ctx = test_ctx(&temp);
    let store = ctx.ensure_store().unwrap();

    let p1 = CanonicalRelPath::parse(".claude/a.json").unwrap();
    let p2 = CanonicalRelPath::parse(".claude/sub/b.json").unwrap();
    let original = b"{\"old\":true}";
    write_regular_with_fs(&ctx.paths, &[], &ctx.fs, &p1, original, 0o600).unwrap();
    // Block p2 write by placing a regular file where its parent directory must be.
    let blocker = CanonicalRelPath::parse(".claude/sub").unwrap();
    write_regular_with_fs(&ctx.paths, &[], &ctx.fs, &blocker, b"not-a-dir", 0o600).unwrap();

    let missing_digest = sha256_bytes(b"missing-blob-bytes");
    let targets = vec![
        RestoreTarget {
            path: p1.clone(),
            kind: EntryKind::Regular,
            digest: Some(sha256_bytes(b"{\"new\":1}")),
            mode: 0o600,
        },
        RestoreTarget {
            path: p2,
            kind: EntryKind::Regular,
            digest: Some(sha256_bytes(b"{\"new\":2}")),
            mode: 0o600,
        },
    ];
    let payloads = vec![
        Some(Zeroizing::new(b"{\"new\":1}".to_vec())),
        Some(Zeroizing::new(b"{\"new\":2}".to_vec())),
    ];
    let rollback = vec![
        RollbackEntry::Regular {
            path: p1,
            digest: missing_digest,
            mode: 0o600,
        },
        RollbackEntry::Remove(CanonicalRelPath::parse(".claude/sub/b.json").unwrap()),
    ];

    let err = apply_targets_with_rollback(
        &ctx,
        &store,
        &targets,
        &payloads,
        &rollback,
        ApplyPolicy {
            symlink_policy: SymlinkPolicy::PlatformDefault,
            include_credentials: false,
        },
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::IoError);
    assert!(
        err.message.contains("rollback failed"),
        "expected rollback error in message, got: {}",
        err.message
    );
    assert!(err.hint.is_some());
}

#[test]
fn apply_targets_with_fs_should_skip_unchanged_regular_files_and_not_count_them() {
    let temp = TempDir::new().unwrap();
    let ctx = test_ctx(&temp);
    let store = ctx.ensure_store().unwrap();
    let mem = bak_os::test_util::MemoryFs::new();
    let root = OsFs::verify_root(&ctx.paths.config_root).unwrap();

    let unchanged_canon = CanonicalRelPath::parse(".config/opencode/unchanged.json").unwrap();
    let changed_canon = CanonicalRelPath::parse(".config/opencode/changed.json").unwrap();
    let unchanged_rel = CanonicalRelPath::parse("opencode/unchanged.json").unwrap();
    let changed_rel = CanonicalRelPath::parse("opencode/changed.json").unwrap();

    let same_bytes = br#"{"same":true}"#;
    let old_bytes = br#"{"v":1}"#;
    let new_bytes = br#"{"v":2}"#;
    mem.write_atomic(&root, &unchanged_rel, same_bytes, 0o600)
        .unwrap();
    mem.write_atomic(&root, &changed_rel, old_bytes, 0o600)
        .unwrap();

    let targets = vec![
        RestoreTarget {
            path: unchanged_canon.clone(),
            kind: EntryKind::Regular,
            digest: Some(sha256_bytes(same_bytes)),
            mode: 0o600,
        },
        RestoreTarget {
            path: changed_canon.clone(),
            kind: EntryKind::Regular,
            digest: Some(sha256_bytes(new_bytes)),
            mode: 0o600,
        },
    ];
    let payloads = vec![
        Some(Zeroizing::new(same_bytes.to_vec())),
        Some(Zeroizing::new(new_bytes.to_vec())),
    ];
    let rollback = vec![
        RollbackEntry::Regular {
            path: unchanged_canon,
            digest: sha256_bytes(same_bytes),
            mode: 0o600,
        },
        RollbackEntry::Regular {
            path: changed_canon,
            digest: sha256_bytes(old_bytes),
            mode: 0o600,
        },
    ];

    let (applied, warnings) = apply_targets_with_fs(
        &ctx.paths,
        &[],
        &store,
        &mem,
        &targets,
        &payloads,
        &rollback,
        ApplyPolicy {
            symlink_policy: SymlinkPolicy::PlatformDefault,
            include_credentials: false,
        },
    )
    .unwrap();
    assert_eq!(applied, 1);
    assert_eq!(warnings, Vec::<String>::new());
    assert_eq!(mem.read_file(&root, &changed_rel).unwrap(), new_bytes);
    assert_eq!(mem.read_file(&root, &unchanged_rel).unwrap(), same_bytes);
}

#[test]
fn symlink_policy_should_always_reject_escaping_target_under_every_policy() {
    let temp = TempDir::new().unwrap();
    let ctx = test_ctx(&temp);
    let store = ctx.ensure_store().unwrap();
    let good_path = CanonicalRelPath::parse(".config/opencode/opencode.json").unwrap();
    let escape_path = CanonicalRelPath::parse(".config/opencode/escape").unwrap();
    let good_bytes = br#"{"theme":"nord"}"#;

    for policy in [
        SymlinkPolicy::PlatformDefault,
        SymlinkPolicy::PreserveRelative,
        SymlinkPolicy::CopyContent,
        SymlinkPolicy::Skip,
    ] {
        let mem = bak_os::test_util::MemoryFs::new();
        let root = OsFs::verify_root(&ctx.paths.config_root).unwrap();
        let existing = CanonicalRelPath::parse("opencode/escape").unwrap();
        mem.write_atomic(&root, &existing, b"keep-me", 0o600)
            .unwrap();

        let targets = vec![
            RestoreTarget {
                path: escape_path.clone(),
                kind: EntryKind::Symlink {
                    target: "../../outside".to_owned(),
                },
                digest: None,
                mode: 0o777,
            },
            RestoreTarget {
                path: good_path.clone(),
                kind: EntryKind::Regular,
                digest: Some(sha256_bytes(good_bytes)),
                mode: 0o600,
            },
        ];
        let payloads = vec![None, Some(Zeroizing::new(good_bytes.to_vec()))];
        let rollback = vec![
            RollbackEntry::Remove(escape_path.clone()),
            RollbackEntry::Remove(good_path.clone()),
        ];

        let (applied, warnings) = apply_targets_with_fs(
            &ctx.paths,
            &[],
            &store,
            &mem,
            &targets,
            &payloads,
            &rollback,
            ApplyPolicy {
                symlink_policy: policy,
                include_credentials: false,
            },
        )
        .unwrap();

        assert_eq!(applied, 1, "policy={policy:?}");
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("non-relative or root-escaping")),
            "policy={policy:?}, warnings={warnings:?}"
        );
        assert_eq!(mem.read_file(&root, &existing).unwrap(), b"keep-me");
        assert_eq!(
            mem.read_file(
                &root,
                &CanonicalRelPath::parse("opencode/opencode.json").unwrap()
            )
            .unwrap(),
            good_bytes
        );
    }
}

#[test]
fn symlink_policy_skip_should_preserve_existing_entry_and_apply_siblings() {
    let temp = TempDir::new().unwrap();
    let ctx = test_ctx(&temp);
    let store = ctx.ensure_store().unwrap();
    let mem = bak_os::test_util::MemoryFs::new();
    let home_root = OsFs::verify_root(&ctx.paths.home_dir).unwrap();

    let existing = CanonicalRelPath::parse(".claude/link.json").unwrap();
    mem.write_atomic(&home_root, &existing, b"original", 0o600)
        .unwrap();

    let sibling = CanonicalRelPath::parse(".claude/settings.json").unwrap();
    let sibling_bytes = br#"{"ok":true}"#;
    let targets = vec![
        RestoreTarget {
            path: existing.clone(),
            kind: EntryKind::Symlink {
                target: "settings.json".to_owned(),
            },
            digest: None,
            mode: 0o777,
        },
        RestoreTarget {
            path: sibling.clone(),
            kind: EntryKind::Regular,
            digest: Some(sha256_bytes(sibling_bytes)),
            mode: 0o600,
        },
    ];
    let payloads = vec![None, Some(Zeroizing::new(sibling_bytes.to_vec()))];
    let rollback = vec![
        RollbackEntry::Remove(existing.clone()),
        RollbackEntry::Remove(sibling.clone()),
    ];

    let (applied, warnings) = apply_targets_with_fs(
        &ctx.paths,
        &[],
        &store,
        &mem,
        &targets,
        &payloads,
        &rollback,
        ApplyPolicy {
            symlink_policy: SymlinkPolicy::Skip,
            include_credentials: false,
        },
    )
    .unwrap();

    assert_eq!(applied, 1);
    assert!(warnings.iter().any(|w| w.contains("symlink_policy=skip")));
    assert_eq!(mem.read_file(&home_root, &existing).unwrap(), b"original");
    assert_eq!(mem.read_file(&home_root, &sibling).unwrap(), sibling_bytes);
}

#[test]
fn symlink_policy_copy_content_should_copy_batch_and_safe_live_targets() {
    let temp = TempDir::new().unwrap();
    let ctx = test_ctx(&temp);
    let store = ctx.ensure_store().unwrap();
    let mem = bak_os::test_util::MemoryFs::new();
    let home_root = OsFs::verify_root(&ctx.paths.home_dir).unwrap();

    let live_regular = CanonicalRelPath::parse(".claude/shared.txt").unwrap();
    mem.write_atomic(&home_root, &live_regular, b"from-live", 0o644)
        .unwrap();

    let batch_target = CanonicalRelPath::parse(".claude/batch.json").unwrap();
    let batch_bytes = br#"{"batch":1}"#;
    let link_batch = CanonicalRelPath::parse(".claude/link_batch.json").unwrap();
    let link_live = CanonicalRelPath::parse(".claude/link_live.txt").unwrap();
    let targets = vec![
        // Symlink before its target in batch order must still resolve from payloads.
        RestoreTarget {
            path: link_batch.clone(),
            kind: EntryKind::Symlink {
                target: "batch.json".to_owned(),
            },
            digest: None,
            mode: 0o777,
        },
        RestoreTarget {
            path: batch_target,
            kind: EntryKind::Regular,
            digest: Some(sha256_bytes(batch_bytes)),
            mode: 0o600,
        },
        RestoreTarget {
            path: link_live.clone(),
            kind: EntryKind::Symlink {
                target: "shared.txt".to_owned(),
            },
            digest: None,
            mode: 0o777,
        },
    ];
    let payloads = vec![None, Some(Zeroizing::new(batch_bytes.to_vec())), None];
    let rollback = targets
        .iter()
        .map(|t| RollbackEntry::Remove(t.path.clone()))
        .collect::<Vec<_>>();

    let (applied, _warnings) = apply_targets_with_fs(
        &ctx.paths,
        &[],
        &store,
        &mem,
        &targets,
        &payloads,
        &rollback,
        ApplyPolicy {
            symlink_policy: SymlinkPolicy::CopyContent,
            include_credentials: false,
        },
    )
    .unwrap();

    assert_eq!(applied, 3);
    assert_eq!(mem.read_file(&home_root, &link_batch).unwrap(), batch_bytes);
    assert_eq!(
        mem.metadata(&home_root, &link_batch).unwrap().mode & 0o777,
        0o600
    );
    assert_eq!(mem.read_file(&home_root, &link_live).unwrap(), b"from-live");
    assert_eq!(
        mem.metadata(&home_root, &link_live).unwrap().mode & 0o777,
        0o644
    );
}

#[test]
fn symlink_policy_copy_content_should_skip_credentials_chains_and_untracked_targets() {
    let temp = TempDir::new().unwrap();
    let ctx = test_ctx(&temp);
    let store = ctx.ensure_store().unwrap();
    let mem = bak_os::test_util::MemoryFs::new();
    let home_root = OsFs::verify_root(&ctx.paths.home_dir).unwrap();

    let live_regular = CanonicalRelPath::parse(".claude/shared.txt").unwrap();
    mem.write_atomic(&home_root, &live_regular, b"from-live", 0o644)
        .unwrap();
    let live_cred = CanonicalRelPath::parse(".claude/.credentials.json").unwrap();
    mem.write_atomic(&home_root, &live_cred, b"secret-token", 0o600)
        .unwrap();
    let live_chain = CanonicalRelPath::parse(".claude/chain_target").unwrap();
    mem.create_symlink_relative(&home_root, &live_chain, "shared.txt")
        .unwrap();
    let outside_harness = CanonicalRelPath::parse(".bashrc").unwrap();
    mem.write_atomic(&home_root, &outside_harness, b"export X=1", 0o600)
        .unwrap();

    let link_cred = CanonicalRelPath::parse(".claude/link_cred.txt").unwrap();
    let link_chain = CanonicalRelPath::parse(".claude/link_chain.txt").unwrap();
    let link_outside = CanonicalRelPath::parse(".claude/link_outside.txt").unwrap();
    let targets = vec![
        RestoreTarget {
            path: link_cred.clone(),
            kind: EntryKind::Symlink {
                target: ".credentials.json".to_owned(),
            },
            digest: None,
            mode: 0o777,
        },
        RestoreTarget {
            path: link_chain.clone(),
            kind: EntryKind::Symlink {
                target: "chain_target".to_owned(),
            },
            digest: None,
            mode: 0o777,
        },
        RestoreTarget {
            path: link_outside.clone(),
            kind: EntryKind::Symlink {
                target: "../.bashrc".to_owned(),
            },
            digest: None,
            mode: 0o777,
        },
    ];
    let payloads = vec![None, None, None];
    let rollback = targets
        .iter()
        .map(|t| RollbackEntry::Remove(t.path.clone()))
        .collect::<Vec<_>>();

    let (applied, warnings) = apply_targets_with_fs(
        &ctx.paths,
        &[],
        &store,
        &mem,
        &targets,
        &payloads,
        &rollback,
        ApplyPolicy {
            symlink_policy: SymlinkPolicy::CopyContent,
            include_credentials: false,
        },
    )
    .unwrap();

    assert_eq!(applied, 0);
    assert!(matches!(
        mem.metadata(&home_root, &link_cred),
        Err(FsError::NotFound)
    ));
    assert!(matches!(
        mem.metadata(&home_root, &link_chain),
        Err(FsError::NotFound)
    ));
    assert!(matches!(
        mem.metadata(&home_root, &link_outside),
        Err(FsError::NotFound)
    ));
    assert!(warnings.iter().any(|w| w.contains("excluded by policy")));
    assert!(warnings.iter().any(|w| w.contains("nested symlink")));
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("outside tracked agent directories"))
    );
}

#[test]
fn macos_opencode_legacy_prefix_maps_to_override_and_kilo_copy_source_stays_authored_only() {
    use crate::collect::{agent_for_path, is_allowed_live_copy_source, resolve_live_location};

    let mac_paths = EnvPaths::from_env_map(
        bak_core::OsPlatform::MacOs,
        &[("HOME".to_owned(), "/Users/u".to_owned())],
    )
    .unwrap();
    let legacy = CanonicalRelPath::parse("opencode/opencode.json").unwrap();
    let modern = CanonicalRelPath::parse(".config/opencode/opencode.json").unwrap();
    let override_env = vec![("OPENCODE_CONFIG_DIR".to_owned(), "/custom/oc".to_owned())];

    let legacy_override = resolve_live_location(&mac_paths, &override_env, &legacy).unwrap();
    assert_eq!(legacy_override.base_dir, std::path::Path::new("/custom/oc"));
    assert_eq!(legacy_override.rel_path.as_str(), "opencode.json");

    let modern_override = resolve_live_location(&mac_paths, &override_env, &modern).unwrap();
    assert_eq!(modern_override.base_dir, std::path::Path::new("/custom/oc"));
    assert_eq!(modern_override.rel_path.as_str(), "opencode.json");

    let legacy_default = resolve_live_location(&mac_paths, &[], &legacy).unwrap();
    assert_eq!(legacy_default.base_dir, std::path::Path::new("/Users/u"));
    assert_eq!(
        legacy_default.rel_path.as_str(),
        ".config/opencode/opencode.json"
    );

    let linux_paths = EnvPaths::from_env_map(
        bak_core::OsPlatform::Linux,
        &[("HOME".to_owned(), "/home/u".to_owned())],
    )
    .unwrap();
    let linux_legacy = resolve_live_location(&linux_paths, &[], &legacy).unwrap();
    assert_eq!(linux_legacy.base_dir, std::path::Path::new("/home/u"));
    assert_eq!(linux_legacy.rel_path.as_str(), "opencode/opencode.json");

    let kilo_rule = CanonicalRelPath::parse(".kilo/rules/team.md").unwrap();
    let kilo_cfg = CanonicalRelPath::parse(".kilo/kilo.jsonc").unwrap();
    let kilo_unlisted = CanonicalRelPath::parse(".kilo/notes.txt").unwrap();
    let kilo_skip = CanonicalRelPath::parse(".kilo/rules/node_modules/pkg.js").unwrap();
    assert_eq!(agent_for_path(&kilo_rule), Some("kilocode"));
    assert_eq!(agent_for_path(&kilo_unlisted), Some("kilocode"));
    assert!(is_allowed_live_copy_source(&kilo_rule));
    assert!(is_allowed_live_copy_source(&kilo_cfg));
    assert!(!is_allowed_live_copy_source(&kilo_unlisted));
    assert!(!is_allowed_live_copy_source(&kilo_skip));
}

#[test]
fn unsupported_symlinks_should_fallback_or_skip_without_rolling_back_or_deleting_existing() {
    let temp = TempDir::new().unwrap();
    let ctx = test_ctx(&temp);
    let store = ctx.ensure_store().unwrap();

    let existing = CanonicalRelPath::parse(".claude/link.json").unwrap();
    let sibling = CanonicalRelPath::parse(".claude/settings.json").unwrap();
    let sibling_bytes = br#"{"saved":true}"#;
    let targets = vec![
        RestoreTarget {
            path: existing.clone(),
            kind: EntryKind::Symlink {
                target: "settings.json".to_owned(),
            },
            digest: None,
            mode: 0o777,
        },
        RestoreTarget {
            path: sibling.clone(),
            kind: EntryKind::Regular,
            digest: Some(sha256_bytes(sibling_bytes)),
            mode: 0o600,
        },
    ];
    let payloads = vec![None, Some(Zeroizing::new(sibling_bytes.to_vec()))];
    let rollback = vec![
        RollbackEntry::Remove(existing.clone()),
        RollbackEntry::Remove(sibling.clone()),
    ];

    // PreserveRelative on unsupported OS: skip with actionable warning and keep pre-existing file.
    let mem_preserve = bak_os::test_util::MemoryFs::new();
    mem_preserve.set_simulate_unsupported_symlinks(true);
    let home_root = OsFs::verify_root(&ctx.paths.home_dir).unwrap();
    mem_preserve
        .write_atomic(&home_root, &existing, b"pre-existing", 0o600)
        .unwrap();
    let (applied, warnings) = apply_targets_with_fs(
        &ctx.paths,
        &[],
        &store,
        &mem_preserve,
        &targets,
        &payloads,
        &rollback,
        ApplyPolicy {
            symlink_policy: SymlinkPolicy::PreserveRelative,
            include_credentials: false,
        },
    )
    .unwrap();
    assert_eq!(applied, 1);
    assert_eq!(
        mem_preserve.read_file(&home_root, &existing).unwrap(),
        b"pre-existing"
    );
    assert_eq!(
        mem_preserve.read_file(&home_root, &sibling).unwrap(),
        sibling_bytes
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("does not support relative symlinks"))
    );

    // PlatformDefault on unsupported OS: copy resolved regular target content cleanly.
    let mem_default = bak_os::test_util::MemoryFs::new();
    mem_default.set_simulate_unsupported_symlinks(true);
    let (applied_default, warnings_default) = apply_targets_with_fs(
        &ctx.paths,
        &[],
        &store,
        &mem_default,
        &targets,
        &payloads,
        &rollback,
        ApplyPolicy {
            symlink_policy: SymlinkPolicy::PlatformDefault,
            include_credentials: false,
        },
    )
    .unwrap();
    assert_eq!(applied_default, 2);
    assert_eq!(
        mem_default.read_file(&home_root, &existing).unwrap(),
        sibling_bytes
    );
    assert_eq!(
        mem_default.read_file(&home_root, &sibling).unwrap(),
        sibling_bytes
    );
    assert!(
        warnings_default
            .iter()
            .any(|w| w.contains("symlinks unsupported on this platform"))
    );
}

#[test]
fn run_import_should_report_applied_count_and_skipped_symlink_warnings() {
    let temp = TempDir::new().unwrap();
    let ctx = test_ctx(&temp);
    let cipher = AgeCipher::new();
    let (sk, pk) = bak_cas::generate_pq_keypair();
    let snap_id = SnapshotId::parse("snap_20261225T053800Z_deadbeef").unwrap();

    let good_bytes = br#"{"theme":"nord"}"#;
    let good_digest = sha256_bytes(good_bytes).to_hex();
    // `.config/opencode/escape` passes bundle-level check (depth 2, `../../outside` stays at root),
    // but on Linux `resolve_live_location` maps it to `config_root/opencode/escape` (depth 1),
    // so `../../outside` escapes `config_root` and is skipped by `apply_targets_with_rollback`.
    let header = serde_json::to_vec(&serde_json::json!({
        "format_version": BUNDLE_FORMAT_VERSION,
        "snapshot_id": snap_id.as_str(),
        "created_at_unix": 1_700_000_000,
        "contains_credentials": false,
        "contains_rotating_auth": false,
        "skipped_credentials": [],
        "entries": [
            {
                "path": ".config/opencode/escape",
                "kind": "symlink",
                "size": "../../outside".len(),
                "mode": 0o777,
                "mtime_unix": 1_700_000_000,
                "symlink_target": "../../outside"
            },
            {
                "path": ".config/opencode/opencode.json",
                "kind": "regular",
                "size": good_bytes.len(),
                "mode": 0o600,
                "mtime_unix": 1_700_000_000,
                "sha256": good_digest
            }
        ]
    }))
    .unwrap();

    let mut frame = Vec::new();
    frame.extend_from_slice(BUNDLE_MAGIC);
    frame.extend_from_slice(&u32::try_from(header.len()).unwrap().to_le_bytes());
    frame.extend_from_slice(&header);
    frame.extend_from_slice(good_bytes);

    let mut ciphertext = Vec::new();
    {
        let mut enc = cipher
            .encrypt_writer_checked(&mut ciphertext, &EncryptionSpec::Recipient(pk))
            .unwrap();
        std::io::Write::write_all(&mut enc, &frame).unwrap();
        enc.finish().unwrap();
    }

    let bundle_path = temp.path().join("bundle.age");
    let id_path = temp.path().join("identity.txt");
    fs::write(&bundle_path, &ciphertext).unwrap();
    fs::write(&id_path, sk.as_bytes()).unwrap();

    let now = 1_766_640_000i64;
    let preview = use_case_import(
        &ctx,
        &ImportInput {
            path: bundle_path.clone(),
            identity: Some(id_path.clone()),
            passphrase_stdin: false,
            passphrase_prompt: false,
            include_credentials: false,
            dry_run: true,
            confirm_token: None,
            agents: Vec::new(),
        },
        &cipher,
        || now,
    )
    .unwrap();
    let token = preview.data.confirm_token.unwrap();

    let applied = use_case_import(
        &ctx,
        &ImportInput {
            path: bundle_path,
            identity: Some(id_path),
            passphrase_stdin: false,
            passphrase_prompt: false,
            include_credentials: false,
            dry_run: false,
            confirm_token: Some(token),
            agents: Vec::new(),
        },
        &cipher,
        || now + 1,
    )
    .unwrap();

    assert_eq!(applied.data.restored_count, 1);
    assert!(
        applied
            .warnings
            .iter()
            .any(|w| w.contains("skipped symlink") && w.contains(".config/opencode/escape")),
        "expected symlink skip warning, got: {:?}",
        applied.warnings
    );
}

#[test]
fn export_to_dir_should_refuse_overwrite_at_same_timestamp() {
    let temp = TempDir::new().unwrap();
    let ctx = test_ctx(&temp);
    let opencode_dir = ctx.paths.config_root.join("opencode");
    let sync_dir = temp.path().join("sync");
    fs::create_dir_all(&opencode_dir).unwrap();
    fs::write(opencode_dir.join("opencode.json"), r#"{"theme":"nord"}"#).unwrap();

    let cipher = AgeCipher::new();
    let (_identity, recipient) = bak_cas::generate_pq_keypair();
    let input = ExportInput {
        out: None,
        to: Some(sync_dir.clone()),
        recipient: Some(recipient),
        passphrase_stdin: false,
        passphrase_prompt: false,
        plain_dir: false,
        include_credentials: false,
        confirm_credentials: false,
        dry_run: false,
    };
    let now = 1_766_640_999i64;
    let first = use_case_export(&ctx, &input, &cipher, now).unwrap();
    assert_eq!(first.data.checksum_file_written, Some(true));
    let bundle_name = first.data.bundle_filename.unwrap();
    assert!(sync_dir.join(&bundle_name).exists());
    assert!(sync_dir.join(format!("{bundle_name}.sha256")).exists());

    let err = use_case_export(&ctx, &input, &cipher, now).unwrap_err();
    assert_eq!(err.code, ErrorCode::ValidationError);
    assert!(err.message.contains("already exists"));
}

fn build_cross_platform_bundle(
    cipher: AgeCipher,
    pk: &str,
    source_platform: Option<&str>,
    claude_bytes: &[u8],
    opencode_bytes: &[u8],
) -> Vec<u8> {
    let mut header = serde_json::json!({
        "format_version": BUNDLE_FORMAT_VERSION,
        "snapshot_id": "snap_20261225T120000Z_abcdef12",
        "created_at_unix": 1_766_664_000i64,
        "contains_credentials": false,
        "contains_rotating_auth": false,
        "skipped_credentials": [],
        "entries": [
            {
                "path": ".claude/settings.json",
                "kind": "regular",
                "size": claude_bytes.len(),
                "mode": 0o600u32,
                "mtime_unix": 1_766_664_000i64,
                "sha256": sha256_bytes(claude_bytes).to_hex()
            },
            {
                "path": ".config/opencode/opencode.json",
                "kind": "regular",
                "size": opencode_bytes.len(),
                "mode": 0o600u32,
                "mtime_unix": 1_766_664_000i64,
                "sha256": sha256_bytes(opencode_bytes).to_hex()
            }
        ]
    });
    if let Some(plat) = source_platform {
        header["source_platform"] = serde_json::Value::String(plat.to_owned());
    }
    let header_bytes = serde_json::to_vec(&header).unwrap();
    let mut frame = Vec::new();
    frame.extend_from_slice(BUNDLE_MAGIC);
    frame.extend_from_slice(&(u32::try_from(header_bytes.len()).unwrap()).to_le_bytes());
    frame.extend_from_slice(&header_bytes);
    frame.extend_from_slice(claude_bytes);
    frame.extend_from_slice(opencode_bytes);

    let mut ciphertext = Vec::new();
    let mut enc = cipher
        .encrypt_writer_checked(&mut ciphertext, &EncryptionSpec::Recipient(pk.to_owned()))
        .unwrap();
    std::io::Write::write_all(&mut enc, &frame).unwrap();
    enc.finish().unwrap();
    ciphertext
}

#[test]
fn import_should_filter_by_agent_and_preview_cross_os_remap() {
    let temp = TempDir::new().unwrap();
    let ctx = test_ctx(&temp);
    let cipher = AgeCipher::new();
    let (sk, pk) = bak_cas::generate_pq_keypair();
    let id_path = temp.path().join("id.txt");
    fs::write(&id_path, sk.as_bytes()).unwrap();

    // Build a cross-OS macOS bundle containing foreign /Users/alice path + 2 agents.
    let opencode_bytes = br#"{"mcp":"/Users/alice/tools/bin"}"#;
    let claude_bytes = br#"{"theme":"light"}"#;
    let cross_path = temp.path().join("cross.age");
    fs::write(
        &cross_path,
        build_cross_platform_bundle(cipher, &pk, Some("macos"), claude_bytes, opencode_bytes),
    )
    .unwrap();
    let now = 1_766_664_010i64;
    let preview = use_case_import(
        &ctx,
        &ImportInput {
            path: cross_path.clone(),
            identity: Some(id_path.clone()),
            passphrase_stdin: false,
            passphrase_prompt: false,
            include_credentials: false,
            dry_run: true,
            confirm_token: None,
            agents: vec!["opencode".to_owned()],
        },
        &cipher,
        || now,
    )
    .unwrap();
    assert_eq!(preview.data.source_platform.as_deref(), Some("macos"));
    assert_eq!(preview.data.target_platform.as_deref(), Some("linux"));
    assert_eq!(
        preview.data.filtered_agents.as_deref(),
        Some(&["opencode".to_owned()][..])
    );
    assert_eq!(preview.data.files.len(), 1);
    assert_eq!(
        preview.data.files[0].mapped_target.as_deref(),
        Some("{{CONFIG}}/opencode/opencode.json")
    );
    assert!(
        preview
            .warnings
            .iter()
            .any(|w| w.contains("macos -> linux"))
    );
    assert!(
        preview
            .warnings
            .iter()
            .any(|w| w.contains("1 foreign home-path reference"))
    );
    assert!(
        !preview.warnings.iter().any(|w| w.contains("alice")),
        "must never leak foreign username"
    );

    let token = preview.data.confirm_token.unwrap();
    let applied = use_case_import(
        &ctx,
        &ImportInput {
            path: cross_path,
            identity: Some(id_path),
            passphrase_stdin: false,
            passphrase_prompt: false,
            include_credentials: false,
            dry_run: false,
            confirm_token: Some(token),
            agents: vec!["opencode".to_owned()],
        },
        &cipher,
        || now + 1,
    )
    .unwrap();
    assert_eq!(applied.data.restored_count, 1);
    assert_eq!(
        fs::read(ctx.paths.config_root.join("opencode/opencode.json")).unwrap(),
        opencode_bytes
    );
    assert!(!ctx.paths.home_dir.join(".claude/settings.json").exists());
}

#[test]
fn import_should_reject_unknown_agent_and_accept_legacy_header() {
    let temp = TempDir::new().unwrap();
    let ctx = test_ctx(&temp);
    let cipher = AgeCipher::new();
    let (sk, pk) = bak_cas::generate_pq_keypair();
    let id_path = temp.path().join("id.txt");
    fs::write(&id_path, sk.as_bytes()).unwrap();

    let legacy_path = temp.path().join("legacy.age");
    fs::write(
        &legacy_path,
        build_cross_platform_bundle(
            cipher,
            &pk,
            None,
            br#"{"theme":"light"}"#,
            br#"{"mcp":"/Users/alice/tools/bin"}"#,
        ),
    )
    .unwrap();
    let now = 1_766_664_010i64;

    let err = use_case_import(
        &ctx,
        &ImportInput {
            path: legacy_path.clone(),
            identity: Some(id_path.clone()),
            passphrase_stdin: false,
            passphrase_prompt: false,
            include_credentials: false,
            dry_run: true,
            confirm_token: None,
            agents: vec!["not-an-agent".to_owned()],
        },
        &cipher,
        || now,
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::ValidationError);

    let legacy_preview = use_case_import(
        &ctx,
        &ImportInput {
            path: legacy_path,
            identity: Some(id_path),
            passphrase_stdin: false,
            passphrase_prompt: false,
            include_credentials: false,
            dry_run: true,
            confirm_token: None,
            agents: Vec::new(),
        },
        &cipher,
        || now,
    )
    .unwrap();
    assert_eq!(legacy_preview.data.source_platform, None);
    assert_eq!(legacy_preview.data.files.len(), 2);
}

#[test]
fn import_should_handle_overrides_empty_filter_and_invalid_source_platform() {
    let temp = TempDir::new().unwrap();
    let mut ctx = test_ctx(&temp);
    let custom_claude = ctx.paths.home_dir.join("custom-claude");
    let external_opencode = temp.path().join("external-opencode");
    fs::create_dir_all(&custom_claude).unwrap();
    fs::create_dir_all(&external_opencode).unwrap();
    ctx.env_overrides = vec![
        (
            "CLAUDE_CONFIG_DIR".to_owned(),
            custom_claude.to_string_lossy().into_owned(),
        ),
        (
            "OPENCODE_CONFIG_DIR".to_owned(),
            external_opencode.to_string_lossy().into_owned(),
        ),
    ];

    let cipher = AgeCipher::new();
    let (sk, pk) = bak_cas::generate_pq_keypair();
    let id_path = temp.path().join("id.txt");
    fs::write(&id_path, sk.as_bytes()).unwrap();
    let bundle_path = temp.path().join("bundle.age");
    fs::write(
        &bundle_path,
        build_cross_platform_bundle(cipher, &pk, Some("linux"), b"{}", b"{}"),
    )
    .unwrap();

    // T02: canonical .claude/settings.json matches --agent claude even with CLAUDE_CONFIG_DIR override.
    let claude_preview = use_case_import(
        &ctx,
        &ImportInput {
            path: bundle_path.clone(),
            identity: Some(id_path.clone()),
            passphrase_stdin: false,
            passphrase_prompt: false,
            include_credentials: false,
            dry_run: true,
            confirm_token: None,
            agents: vec!["claude".to_owned()],
        },
        &cipher,
        || 1_766_664_010,
    )
    .unwrap();
    assert_eq!(claude_preview.data.files.len(), 1);
    assert_eq!(claude_preview.data.files[0].path, ".claude/settings.json");

    // T03: external override outside HOME/CONFIG/DATA omits mapped_target with redacted warning.
    let oc_preview = use_case_import(
        &ctx,
        &ImportInput {
            path: bundle_path.clone(),
            identity: Some(id_path.clone()),
            passphrase_stdin: false,
            passphrase_prompt: false,
            include_credentials: false,
            dry_run: true,
            confirm_token: None,
            agents: vec!["opencode".to_owned()],
        },
        &cipher,
        || 1_766_664_010,
    )
    .unwrap();
    assert_eq!(oc_preview.data.files[0].mapped_target, None);
    assert!(
        oc_preview
            .warnings
            .iter()
            .any(|w| w.contains("outside HOME/CONFIG/DATA"))
    );
    assert!(
        !oc_preview
            .warnings
            .iter()
            .any(|w| w.contains("external-opencode"))
    );

    // T12: empty agent selection fails cleanly before minting a token.
    let empty_err = use_case_import(
        &ctx,
        &ImportInput {
            path: bundle_path,
            identity: Some(id_path),
            passphrase_stdin: false,
            passphrase_prompt: false,
            include_credentials: false,
            dry_run: true,
            confirm_token: None,
            agents: vec!["codex".to_owned()],
        },
        &cipher,
        || 1_766_664_010,
    )
    .unwrap_err();
    assert_eq!(empty_err.code, ErrorCode::ValidationError);
    assert!(empty_err.message.contains("no bundle entries matched"));
}

#[test]
fn import_should_reject_unsupported_source_platform() {
    let temp = TempDir::new().unwrap();
    let ctx = test_ctx(&temp);
    let cipher = AgeCipher::new();
    let (sk, pk) = bak_cas::generate_pq_keypair();
    let id_path = temp.path().join("id.txt");
    fs::write(&id_path, sk.as_bytes()).unwrap();
    let bad_plat_path = temp.path().join("bad-plat.age");
    fs::write(
        &bad_plat_path,
        build_cross_platform_bundle(cipher, &pk, Some("freebsd"), b"{}", b"{}"),
    )
    .unwrap();
    let plat_err = use_case_import(
        &ctx,
        &ImportInput {
            path: bad_plat_path,
            identity: Some(id_path),
            passphrase_stdin: false,
            passphrase_prompt: false,
            include_credentials: false,
            dry_run: true,
            confirm_token: None,
            agents: Vec::new(),
        },
        &cipher,
        || 1_766_664_010,
    )
    .unwrap_err();
    assert!(plat_err.message.contains("source_platform"));
}

#[test]
fn export_and_import_should_reject_conflicting_passphrase_prompt_modes() {
    let temp = TempDir::new().unwrap();
    let ctx = test_ctx(&temp);
    let cipher = AgeCipher::new();
    let out_path = temp.path().join("bundle.age");

    for input in [
        ExportInput {
            out: Some(out_path.clone()),
            to: None,
            recipient: None,
            passphrase_stdin: true,
            passphrase_prompt: true,
            plain_dir: false,
            include_credentials: false,
            confirm_credentials: false,
            dry_run: false,
        },
        ExportInput {
            out: Some(out_path.clone()),
            to: None,
            recipient: Some("age1pq1placeholder".to_owned()),
            passphrase_stdin: false,
            passphrase_prompt: true,
            plain_dir: false,
            include_credentials: false,
            confirm_credentials: false,
            dry_run: false,
        },
        ExportInput {
            out: Some(out_path.clone()),
            to: None,
            recipient: None,
            passphrase_stdin: false,
            passphrase_prompt: true,
            plain_dir: true,
            include_credentials: false,
            confirm_credentials: false,
            dry_run: false,
        },
    ] {
        let err = use_case_export(&ctx, &input, &cipher, 1_766_664_010).unwrap_err();
        assert_eq!(err.code, ErrorCode::ValidationError);
        assert!(!out_path.exists());
    }

    for imp in [
        ImportInput {
            path: out_path.clone(),
            identity: None,
            passphrase_stdin: true,
            passphrase_prompt: true,
            include_credentials: false,
            dry_run: true,
            confirm_token: None,
            agents: Vec::new(),
        },
        ImportInput {
            path: out_path,
            identity: Some(temp.path().join("id.txt")),
            passphrase_stdin: false,
            passphrase_prompt: true,
            include_credentials: false,
            dry_run: true,
            confirm_token: None,
            agents: Vec::new(),
        },
    ] {
        let err = use_case_import(&ctx, &imp, &cipher, || 1_766_664_010).unwrap_err();
        assert_eq!(err.code, ErrorCode::ValidationError);
        assert!(err.message.contains("specify only one"));
    }
}

#[test]
fn tty_error_conversion_should_map_variants_to_canonical_codes() {
    let not_tty = crate::wire::CliError::from(bak_os::TtyError::NotATerminal);
    assert_eq!(not_tty.code, ErrorCode::ValidationError);
    assert!(
        not_tty
            .hint
            .as_deref()
            .is_some_and(|h| h.contains("--passphrase-stdin"))
    );

    let mismatch = crate::wire::CliError::from(bak_os::TtyError::Mismatch);
    assert_eq!(mismatch.code, ErrorCode::ValidationError);

    let io_err = crate::wire::CliError::from(bak_os::TtyError::Io {
        context: "test".to_owned(),
    });
    assert_eq!(io_err.code, ErrorCode::IoError);
}
