//! Integration tests covering exact CAS round-trips, rollback, drift, GC, config,
//! diffs, property-based checks, and canonical manifest snapshots.

mod common;

use bak_cas::{
    CasError, DEBOUNCE_REL_PATH, DebounceStatus, FlatCasStore, HISTORY_REL_PATH, LOCK_REL_PATH,
    MANIFEST_FORMAT_VERSION, MAX_DIFF_PAYLOAD_BYTES, RestoreFileAction, SnapshotInputEntry,
    SnapshotRequest, StoredEntryKind, StoredManifest, StoredManifestEntry, apply_restore,
    cap_diff_payload, check_debounce, compute_live_fingerprint, compute_snapshot_id,
    create_snapshot, diff_bytes, diff_bytes_with_policy, format_rfc3339_utc, format_utc_timestamp,
    load_config, preview_restore, save_config, sha256_bytes, undo_latest_restore,
};
use bak_core::{
    AppConfig, CanonicalRelPath, CoreError, DiffStatus, EntryKind, RestoreError, SensitivityClass,
    SnapshotReason, SymlinkPolicy, VerifiedRoot, mask_secret,
};
use common::MockFs;
use proptest::prelude::*;

#[expect(clippy::unwrap_used, reason = "test fixture helper")]
fn store_root() -> VerifiedRoot {
    VerifiedRoot::from_checked_string("/mock/store".to_owned()).unwrap()
}

#[expect(clippy::unwrap_used, reason = "test fixture helper")]
fn live_root() -> VerifiedRoot {
    VerifiedRoot::from_checked_string("/mock/home".to_owned()).unwrap()
}

#[expect(clippy::unwrap_used, reason = "test fixture helper")]
fn config_root() -> VerifiedRoot {
    VerifiedRoot::from_checked_string("/mock/config".to_owned()).unwrap()
}

#[expect(clippy::unwrap_used, reason = "test fixture helper")]
fn rel(raw: &str) -> CanonicalRelPath {
    CanonicalRelPath::parse(raw).unwrap()
}

fn assert_live_eq(fs: &MockFs, root: &VerifiedRoot, files: &[(&str, &[u8])]) {
    for &(path, expected) in files {
        assert_eq!(
            fs.raw_read(root, path).as_deref(),
            Some(expected),
            "unexpected content for {path}"
        );
    }
}

fn reg_entry(path: &str, bytes: &[u8], mode: u32, mtime_unix: i64) -> SnapshotInputEntry {
    SnapshotInputEntry {
        path: rel(path),
        kind: EntryKind::Regular,
        mode,
        mtime_unix,
        bytes: Some(bytes.to_vec()),
    }
}

#[test]
fn crit1_exact_roundtrip_secret_invalid_json_crlf_binary_snap_diff_restore_undo() {
    let fs = MockFs::new();
    let store = FlatCasStore::new(store_root());
    let home = live_root();
    let cfg = AppConfig::default();

    let opencode_v1 =
        br#"{"provider":{"openai":{"apiKey":"sk-test-inline-999999"}},"theme":"catppuccin"}"#;
    let invalid_json_v1 = b"{not valid json,,,\nline2\n";
    let crlf_v1 = b"first=1\r\nsecond=2\r\nthird=3\r\n";
    let binary_v1: &[u8] = &[0x00, 0x01, 0xfe, 0xff, 0x80, 0x42, 0x00, 0x0a];

    fs.seed_file(&home, ".config/opencode/opencode.json", opencode_v1, 0o600);
    fs.seed_file(&home, ".claude/broken.json", invalid_json_v1, 0o644);
    fs.seed_file(&home, ".codex/windows.ini", crlf_v1, 0o644);
    fs.seed_file(&home, ".cursor/state.bin", binary_v1, 0o600);

    // 1. Capture v1 snapshot (exact raw bytes preserved, zero redaction placeholders).
    let snap1 = create_snapshot(
        &store,
        &fs,
        SnapshotRequest {
            reason: SnapshotReason::Manual,
            label: Some("v1"),
            now_unix: 1_766_640_430,
            if_changed: false,
            config: &cfg,
            entries: vec![
                reg_entry(".config/opencode/opencode.json", opencode_v1, 0o600, 100),
                reg_entry(".claude/broken.json", invalid_json_v1, 0o644, 101),
                reg_entry(".codex/windows.ini", crlf_v1, 0o644, 102),
                reg_entry(".cursor/state.bin", binary_v1, 0o600, 103),
            ],
        },
    )
    .unwrap();
    assert!(snap1.created);
    let snap1_id = snap1.snapshot_id.unwrap();

    // 2. Mutate live files to v2.
    let opencode_v2 = br#"{"provider":{"openai":{"apiKey":"sk-mutated-000000"}},"theme":"tokyo"}"#;
    let invalid_json_v2 = b"{still broken,,,\nmutated\n";
    let crlf_v2 = b"first=1\r\nsecond=CHANGED\r\nthird=3\r\n";
    let binary_v2: &[u8] = &[0xde, 0xad, 0xbe, 0xef, 0x00, 0x01];

    fs.seed_file(&home, ".config/opencode/opencode.json", opencode_v2, 0o600);
    fs.seed_file(&home, ".claude/broken.json", invalid_json_v2, 0o644);
    fs.seed_file(&home, ".codex/windows.ini", crlf_v2, 0o644);
    fs.seed_file(&home, ".cursor/state.bin", binary_v2, 0o600);

    // 3. Diff v1 vs v2 (binary emits metadata only, text emits unified hunks).
    let text_diff = diff_bytes(
        &rel(".config/opencode/opencode.json"),
        opencode_v1,
        opencode_v2,
        200,
    );
    assert!(!text_diff.binary);
    assert!(!text_diff.redacted);
    assert_eq!(text_diff.lines_added, 1);
    assert_eq!(text_diff.lines_removed, 1);
    assert!(text_diff.hunks.as_deref().unwrap().contains("catppuccin"));

    let bin_diff = diff_bytes(&rel(".cursor/state.bin"), binary_v1, binary_v2, 200);
    assert!(bin_diff.binary);
    assert!(bin_diff.hunks.is_none());
    assert!(bin_diff.sha256_prefix.is_some());
    assert_eq!(bin_diff.size_bytes, Some(binary_v2.len() as u64));

    // 4. Preview & apply restore to v1.
    let (dry_run, preview) =
        preview_restore(&store, &fs, &home, &snap1_id, 1_766_640_500, false).unwrap();
    assert_eq!(preview.target_snapshot_id, snap1_id);
    assert!(preview.confirm_token.starts_with("ctok_"));
    assert_eq!(preview.confirm_token.len(), 21);

    let applied = apply_restore(
        &store,
        &fs,
        &home,
        dry_run,
        &preview.confirm_token,
        1_766_640_501,
        false,
    )
    .unwrap();
    assert_eq!(applied.restored_count, 4);
    assert_live_eq(
        &fs,
        &home,
        &[
            (".config/opencode/opencode.json", opencode_v1),
            (".claude/broken.json", invalid_json_v1),
            (".codex/windows.ini", crlf_v1),
            (".cursor/state.bin", binary_v1),
        ],
    );

    // 5. Undo restores the PreRestore safety snapshot (v2) 100% byte-for-byte.
    let undone = undo_latest_restore(&store, &fs, &home, 1_766_640_600, false).unwrap();
    assert_eq!(undone.target_snapshot_id, applied.safety_snapshot_id);
    assert_live_eq(
        &fs,
        &home,
        &[
            (".config/opencode/opencode.json", opencode_v2),
            (".claude/broken.json", invalid_json_v2),
            (".codex/windows.ini", crlf_v2),
            (".cursor/state.bin", binary_v2),
        ],
    );
}

#[test]
fn apply_restore_rolls_back_first_file_and_removes_created_file_on_mid_batch_failure() {
    let fs = MockFs::new();
    let store = FlatCasStore::new(store_root());
    let home = live_root();
    let cfg = AppConfig::default();

    let v1_a = b"alpha-v1";
    let v1_b = b"beta-v1";
    let v1_c = b"gamma-v1";
    let snap = create_snapshot(
        &store,
        &fs,
        SnapshotRequest {
            reason: SnapshotReason::Manual,
            label: None,
            now_unix: 1_766_640_000,
            if_changed: false,
            config: &cfg,
            entries: vec![
                reg_entry("a.txt", v1_a, 0o600, 1),
                reg_entry("b.txt", v1_b, 0o600, 2),
                reg_entry("c.txt", v1_c, 0o600, 3),
            ],
        },
    )
    .unwrap();
    let snap_id = snap.snapshot_id.unwrap();

    // Live state: a.txt mutated, b.txt absent, c.txt mutated.
    let live_a = b"alpha-live";
    let live_c = b"gamma-live";
    fs.seed_file(&home, "a.txt", live_a, 0o644);
    fs.seed_file(&home, "c.txt", live_c, 0o644);

    let (plan, preview) =
        preview_restore(&store, &fs, &home, &snap_id, 1_766_640_010, false).unwrap();
    assert_eq!(preview.files[1].action, RestoreFileAction::Create);

    // PreRestore safety snapshot performs: put_blob(a), put_blob(c), put_manifest, upsert_history = 4 writes.
    // Wait: inject on the 2nd apply write by counting after safety snapshot via helper?
    // Better: compute exact write count during a dry rehearsal? No — MockFs lets us inject after preview!
    // Safety snapshot writes: 2 new blobs (live_a, live_c) + 1 manifest + 1 history.jsonl = 4 writes.
    // Apply writes: 5th = a.txt (succeeds), 6th = b.txt (succeeds), 7th = c.txt (FAILS!).
    fs.fail_next_write_attempt(7);

    let err = apply_restore(
        &store,
        &fs,
        &home,
        plan,
        &preview.confirm_token,
        1_766_640_011,
        false,
    )
    .unwrap_err();
    assert!(
        matches!(err, CasError::ApplyFailedRolledBack { .. }),
        "expected rollback success error, got {err:?}"
    );

    // Verify a.txt restored back to live_a with mode 0o644, b.txt removed, c.txt untouched!
    assert_eq!(
        fs.raw_read(&home, "a.txt").as_deref(),
        Some(live_a.as_slice())
    );
    assert_eq!(fs.raw_mode(&home, "a.txt"), Some(0o644));
    assert!(!fs.exists(&home, "b.txt"));
    assert_eq!(
        fs.raw_read(&home, "c.txt").as_deref(),
        Some(live_c.as_slice())
    );
}

#[test]
fn apply_restore_rejects_drift_expired_and_wrong_token_without_writes() {
    let fs = MockFs::new();
    let store = FlatCasStore::new(store_root());
    let home = live_root();
    let cfg = AppConfig::default();

    let snap = create_snapshot(
        &store,
        &fs,
        SnapshotRequest {
            reason: SnapshotReason::Manual,
            label: None,
            now_unix: 1_766_640_000,
            if_changed: false,
            config: &cfg,
            entries: vec![reg_entry(".claude/settings.json", b"v1", 0o600, 1)],
        },
    )
    .unwrap();
    let snap_id = snap.snapshot_id.unwrap();
    fs.seed_file(&home, ".claude/settings.json", b"v2", 0o600);

    // Drift conflict test.
    let (plan, preview) =
        preview_restore(&store, &fs, &home, &snap_id, 1_766_640_010, false).unwrap();
    fs.seed_file(&home, ".claude/settings.json", b"v3-drift", 0o600);
    fs.reset_counters();
    let err = apply_restore(
        &store,
        &fs,
        &home,
        plan,
        &preview.confirm_token,
        1_766_640_020,
        false,
    )
    .unwrap_err();
    assert_eq!(
        err,
        CasError::Core(CoreError::Restore(RestoreError::DriftConflict))
    );
    assert_eq!(fs.mutation_counts(), (0, 0, 0, 0));
    assert_eq!(
        fs.raw_read(&home, ".claude/settings.json").as_deref(),
        Some(b"v3-drift".as_slice())
    );

    // Expired token test.
    let (plan, preview) =
        preview_restore(&store, &fs, &home, &snap_id, 1_766_640_100, false).unwrap();
    fs.reset_counters();
    let err = apply_restore(
        &store,
        &fs,
        &home,
        plan,
        &preview.confirm_token,
        preview.expires_at_unix,
        false,
    )
    .unwrap_err();
    assert_eq!(
        err,
        CasError::Core(CoreError::Restore(RestoreError::TokenExpired))
    );
    assert_eq!(fs.mutation_counts(), (0, 0, 0, 0));

    // Wrong token test.
    let (plan, _) = preview_restore(&store, &fs, &home, &snap_id, 1_766_640_100, false).unwrap();
    fs.reset_counters();
    let err = apply_restore(
        &store,
        &fs,
        &home,
        plan,
        "ctok_0000000000000000",
        1_766_640_101,
        false,
    )
    .unwrap_err();
    assert_eq!(
        err,
        CasError::Core(CoreError::Restore(RestoreError::TokenMismatch))
    );
    assert_eq!(fs.mutation_counts(), (0, 0, 0, 0));
}

#[test]
fn gc_respects_exclusive_store_lock() {
    let fs = MockFs::new();
    let store = FlatCasStore::new(store_root());
    fs.pre_lock(store.root(), LOCK_REL_PATH);
    let err = store.gc_unreferenced(&fs, 1, 1_766_640_010).unwrap_err();
    assert_eq!(err, CasError::StoreLocked);
}

#[test]
fn gc_aborts_on_corrupt_manifest_and_sweeps_orphans_when_healthy() {
    let fs = MockFs::new();
    let store = FlatCasStore::new(store_root());
    let cfg = AppConfig::default();

    let s1 = create_snapshot(
        &store,
        &fs,
        SnapshotRequest {
            reason: SnapshotReason::Manual,
            label: Some("old"),
            now_unix: 1_766_640_001,
            if_changed: false,
            config: &cfg,
            entries: vec![reg_entry("a.txt", b"old-unique", 0o600, 1)],
        },
    )
    .unwrap()
    .snapshot_id
    .unwrap();

    let s2 = create_snapshot(
        &store,
        &fs,
        SnapshotRequest {
            reason: SnapshotReason::Manual,
            label: Some("keep"),
            now_unix: 1_766_640_002,
            if_changed: false,
            config: &cfg,
            entries: vec![reg_entry("a.txt", b"new-live", 0o600, 2)],
        },
    )
    .unwrap()
    .snapshot_id
    .unwrap();

    let old_digest = sha256_bytes(b"old-unique");
    let new_digest = sha256_bytes(b"new-live");
    let orphan = store.put_blob(&fs, b"orphan-data").unwrap();
    assert!(orphan.was_new);

    // Inject a corrupt manifest -> GC must abort deleting zero blobs or manifests.
    fs.seed_file(
        store.root(),
        "manifests/snap_20261225T052710Z_deadbeef.json",
        b"{corrupt",
        0o600,
    );
    let err = store.gc_unreferenced(&fs, 1, 1_766_640_010).unwrap_err();
    assert_eq!(err, CasError::CorruptManifests { count: 1 });
    assert!(store.get_manifest(&fs, &s1).is_ok());
    assert!(store.get_manifest(&fs, &s2).is_ok());
    assert!(store.get_blob_verified(&fs, &old_digest).is_ok());
    assert!(store.get_blob_verified(&fs, &new_digest).is_ok());
    assert!(store.get_blob_verified(&fs, &orphan.digest).is_ok());

    // Remove corrupt manifest -> GC keeps only s2 and new_digest, deletes s1, old_digest, orphan.
    fs.remove_raw(
        store.root(),
        "manifests/snap_20261225T052710Z_deadbeef.json",
    );
    let stats = store.gc_unreferenced(&fs, 1, 1_766_640_020).unwrap();
    assert_eq!(stats.manifests_kept, 1);
    assert_eq!(stats.manifests_pruned, 1);
    assert_eq!(stats.blobs_kept, 1);
    assert_eq!(stats.blobs_deleted, 2);
    assert!(stats.bytes_reclaimed > 0);
    assert!(store.get_manifest(&fs, &s1).is_err());
    assert!(store.get_manifest(&fs, &s2).is_ok());
    assert!(store.get_blob_verified(&fs, &new_digest).is_ok());
    assert!(store.get_blob_verified(&fs, &old_digest).is_err());
    assert!(store.get_blob_verified(&fs, &orphan.digest).is_err());

    let history = String::from_utf8(fs.raw_read(store.root(), HISTORY_REL_PATH).unwrap()).unwrap();
    assert!(!history.contains(s1.as_str()));
    assert!(history.contains(s2.as_str()));
}

#[test]
fn snapshot_and_restore_skip_omarchy_stock_symlinks_and_tier0_and_preserve_custom_symlinks() {
    use bak_core::SafeFs;

    let fs = MockFs::new();
    let store = FlatCasStore::new(store_root());
    let home = live_root();
    let cfg = AppConfig::default();

    let out = create_snapshot(
        &store,
        &fs,
        SnapshotRequest {
            reason: SnapshotReason::Manual,
            label: None,
            now_unix: 1_766_640_200,
            if_changed: false,
            config: &cfg,
            entries: vec![
                SnapshotInputEntry {
                    path: rel(".claude/skills/omarchy"),
                    kind: EntryKind::Symlink {
                        target: "/usr/share/omarchy/default/agents/skills/omarchy".to_owned(),
                    },
                    mode: 0o777,
                    mtime_unix: 1,
                    bytes: None,
                },
                SnapshotInputEntry {
                    path: rel(".claude/skills/custom"),
                    kind: EntryKind::Symlink {
                        target: "../../shared/custom".to_owned(),
                    },
                    mode: 0o777,
                    mtime_unix: 2,
                    bytes: None,
                },
                reg_entry(".ssh/id_ed25519", b"PRIVATE", 0o600, 3),
                reg_entry(".claude/.credentials.json", b"OAUTH", 0o600, 4),
            ],
        },
    )
    .unwrap();

    assert!(out.created);
    assert_eq!(out.file_count, 1);
    assert_eq!(out.skipped_always_excluded, 1);
    assert_eq!(out.skipped_credentials, 1);
    let snap_id = out.snapshot_id.unwrap();

    let (plan, preview) =
        preview_restore(&store, &fs, &home, &snap_id, 1_766_640_201, false).unwrap();
    assert_eq!(preview.files[0].action, RestoreFileAction::Create);
    apply_restore(
        &store,
        &fs,
        &home,
        plan,
        &preview.confirm_token,
        1_766_640_202,
        false,
    )
    .unwrap();
    assert_eq!(
        fs.read_link(&home, &rel(".claude/skills/custom")).unwrap(),
        "../../shared/custom"
    );
}

#[test]
fn decompression_bomb_and_tampered_blob_are_rejected() {
    let fs = MockFs::new();
    let store = FlatCasStore::with_max_blob_bytes(store_root(), 4096);

    // 256 KiB of zeros compresses tiny, but exceeds 4 KiB cap on read.
    let bomb = vec![0u8; 256 * 1024];
    let put = store.put_blob(&fs, &bomb).unwrap();
    assert!(put.was_new);
    assert!(put.compressed_bytes < 4096);
    let err = store.get_blob_verified(&fs, &put.digest).unwrap_err();
    assert!(matches!(
        err,
        CasError::BlobTooLarge {
            max_bytes: 4096,
            ..
        }
    ));

    // Valid small blob replaced with gzip of different bytes -> IntegrityMismatch.
    let small = store.put_blob(&fs, b"authentic-bytes").unwrap();
    let other = store.put_blob(&fs, b"tampered!-bytes").unwrap();
    let small_hex = small.digest.to_hex();
    let other_hex = other.digest.to_hex();
    let other_gz = fs
        .raw_read(
            store.root(),
            &format!("blobs/sha256/{}/{other_hex}.gz", &other_hex[..2]),
        )
        .unwrap();
    fs.seed_file(
        store.root(),
        &format!("blobs/sha256/{}/{small_hex}.gz", &small_hex[..2]),
        &other_gz,
        0o600,
    );
    let err = store.get_blob_verified(&fs, &small.digest).unwrap_err();
    assert!(matches!(err, CasError::IntegrityMismatch { .. }));
}

#[test]
fn put_blob_should_replace_zero_byte_blob_and_dedup_valid_blob() {
    let fs = MockFs::new();
    let store = FlatCasStore::new(store_root());
    let raw = b"important-config-bytes";
    let first = store.put_blob(&fs, raw).unwrap();
    let hex = first.digest.to_hex();
    let blob_path = format!("blobs/sha256/{}/{hex}.gz", &hex[..2]);

    // Simulate a torn 0-byte blob left behind after a crash before syncfs.
    fs.seed_file(store.root(), &blob_path, b"", 0o600);

    let repaired = store.put_blob(&fs, raw).unwrap();
    assert!(repaired.was_new);
    assert_eq!(repaired.digest, first.digest);
    assert!(repaired.compressed_bytes >= 20);
    assert_eq!(
        store.get_blob_verified(&fs, &first.digest).unwrap(),
        raw.as_slice()
    );

    let deduped = store.put_blob(&fs, raw).unwrap();
    assert!(!deduped.was_new);
    assert_eq!(deduped.digest, first.digest);

    // Empty raw bytes still produce a valid >=20-byte gzip stream; 0-byte file must be replaced.
    let empty = store.put_blob(&fs, b"").unwrap();
    let empty_hex = empty.digest.to_hex();
    let empty_path = format!("blobs/sha256/{}/{empty_hex}.gz", &empty_hex[..2]);
    fs.seed_file(store.root(), &empty_path, b"", 0o600);

    let empty_repaired = store.put_blob(&fs, b"").unwrap();
    assert!(empty_repaired.was_new);
    assert!(empty_repaired.compressed_bytes >= 20);
    assert_eq!(store.get_blob_verified(&fs, &empty.digest).unwrap(), b"");
    assert!(!store.put_blob(&fs, b"").unwrap().was_new);
}

#[test]
fn put_blob_deferred_should_replace_truncated_zero_filled_and_tampered_blobs() {
    let fs = MockFs::new();
    let store = FlatCasStore::new(store_root());
    let raw = b"alpha-beta-gamma-delta-epsilon-zeta-eta-theta-0123456789-abcdef";
    let first = store.put_blob_deferred(&fs, raw).unwrap();
    let hex = first.digest.to_hex();
    let blob_path = format!("blobs/sha256/{}/{hex}.gz", &hex[..2]);
    let valid_gz = fs.raw_read(store.root(), &blob_path).unwrap();
    assert!(valid_gz.len() > 24);

    // Truncated gzip missing its CRC/ISIZE trailer.
    fs.seed_file(
        store.root(),
        &blob_path,
        &valid_gz[..valid_gz.len() - 4],
        0o600,
    );
    let repaired_truncated = store.put_blob_deferred(&fs, raw).unwrap();
    assert!(repaired_truncated.was_new);
    assert_eq!(
        store.get_blob_verified(&fs, &first.digest).unwrap(),
        raw.as_slice()
    );

    // Zero-filled payload longer than minimum gzip header size.
    fs.seed_file(store.root(), &blob_path, &[0u8; 32], 0o600);
    let repaired_zeros = store.put_blob_deferred(&fs, raw).unwrap();
    assert!(repaired_zeros.was_new);
    assert_eq!(
        store.get_blob_verified(&fs, &first.digest).unwrap(),
        raw.as_slice()
    );

    // Valid gzip stream holding the wrong content.
    let other = store.put_blob(&fs, b"different-payload-bytes").unwrap();
    let other_hex = other.digest.to_hex();
    let other_gz = fs
        .raw_read(
            store.root(),
            &format!("blobs/sha256/{}/{other_hex}.gz", &other_hex[..2]),
        )
        .unwrap();
    fs.seed_file(store.root(), &blob_path, &other_gz, 0o600);
    let repaired_wrong = store.put_blob_deferred(&fs, raw).unwrap();
    assert!(repaired_wrong.was_new);
    assert_eq!(
        store.get_blob_verified(&fs, &first.digest).unwrap(),
        raw.as_slice()
    );

    // Intact blob still deduplicates cleanly.
    let deduped = store.put_blob_deferred(&fs, raw).unwrap();
    assert!(!deduped.was_new);
    assert_eq!(deduped.compressed_bytes, valid_gz.len() as u64);
}

#[test]
fn create_snapshot_should_not_reread_committed_unchanged_blobs_on_single_file_change() {
    let fs = MockFs::new();
    let store = FlatCasStore::new(store_root());
    let cfg = AppConfig::default();

    let mut entries: Vec<SnapshotInputEntry> = (0..100)
        .map(|idx| {
            let body = format!(r#"{{"index":{idx},"payload":"unchanged-config-content"}}"#);
            reg_entry(
                &format!("agents/f{idx:03}.json"),
                body.as_bytes(),
                0o600,
                100,
            )
        })
        .collect();
    entries.push(reg_entry("agents/changing.json", br#"{"v":1}"#, 0o600, 100));

    let snap1 = create_snapshot(
        &store,
        &fs,
        SnapshotRequest {
            reason: SnapshotReason::Manual,
            label: Some("base"),
            now_unix: 1_766_640_100,
            if_changed: true,
            config: &cfg,
            entries: entries.clone(),
        },
    )
    .unwrap();
    assert!(snap1.created);
    assert_eq!(snap1.new_blobs, 101);

    // Mutate only 1 file; all 100 unchanged blobs are already in the committed manifest.
    entries.pop();
    entries.push(reg_entry("agents/changing.json", br#"{"v":2}"#, 0o600, 101));
    fs.reset_counters();

    let snap2 = create_snapshot(
        &store,
        &fs,
        SnapshotRequest {
            reason: SnapshotReason::Manual,
            label: Some("one-edit"),
            now_unix: 1_766_640_101,
            if_changed: true,
            config: &cfg,
            entries,
        },
    )
    .unwrap();
    assert!(snap2.created);
    assert_eq!(snap2.new_blobs, 1);
    assert_eq!(
        fs.blob_read_calls(),
        0,
        "unchanged blobs referenced by the latest committed manifest must not be re-read/decompressed"
    );
}

#[test]
fn create_snapshot_should_repair_uncommitted_torn_blob_without_manifest_entry() {
    let fs = MockFs::new();
    let store = FlatCasStore::new(store_root());
    let cfg = AppConfig::default();

    let snap1 = create_snapshot(
        &store,
        &fs,
        SnapshotRequest {
            reason: SnapshotReason::Manual,
            label: Some("base"),
            now_unix: 1_766_640_200,
            if_changed: true,
            config: &cfg,
            entries: vec![reg_entry(
                "agents/base.json",
                br#"{"base":true}"#,
                0o600,
                10,
            )],
        },
    )
    .unwrap();
    assert!(snap1.created);

    // Plant a truncated gzip blob at the content-addressed path of an uncommitted file
    // (simulating a crash between renameat and syncfs/put_manifest).
    let raw = br#"{"crashed":"before-manifest-commit","padding":"0123456789abcdef"}"#;
    let digest = sha256_bytes(raw);
    let hex = digest.to_hex();
    let blob_path = format!("blobs/sha256/{}/{hex}.gz", &hex[..2]);
    let seeded = store.put_blob(&fs, raw).unwrap();
    let valid_gz = fs.raw_read(store.root(), &blob_path).unwrap();
    fs.seed_file(
        store.root(),
        &blob_path,
        &valid_gz[..valid_gz.len() - 4],
        0o600,
    );
    assert_eq!(seeded.digest, digest);

    let snap2 = create_snapshot(
        &store,
        &fs,
        SnapshotRequest {
            reason: SnapshotReason::Manual,
            label: Some("recover"),
            now_unix: 1_766_640_201,
            if_changed: true,
            config: &cfg,
            entries: vec![
                reg_entry("agents/base.json", br#"{"base":true}"#, 0o600, 10),
                reg_entry("agents/crash.json", raw, 0o600, 11),
            ],
        },
    )
    .unwrap();
    assert!(snap2.created);
    assert_eq!(snap2.new_blobs, 1);
    assert_eq!(
        store.get_blob_verified(&fs, &digest).unwrap(),
        raw.as_slice()
    );
}

#[test]
fn create_snapshot_should_repair_committed_blob_if_below_min_gzip_size() {
    let fs = MockFs::new();
    let store = FlatCasStore::new(store_root());
    let cfg = AppConfig::default();

    let raw = br#"{"committed":"then-zeroed"}"#;
    let digest = sha256_bytes(raw);
    let hex = digest.to_hex();
    let blob_path = format!("blobs/sha256/{}/{hex}.gz", &hex[..2]);

    let snap1 = create_snapshot(
        &store,
        &fs,
        SnapshotRequest {
            reason: SnapshotReason::Manual,
            label: Some("base"),
            now_unix: 1_766_640_300,
            if_changed: true,
            config: &cfg,
            entries: vec![reg_entry("agents/a.json", raw, 0o600, 10)],
        },
    )
    .unwrap();
    assert!(snap1.created);

    fs.seed_file(store.root(), &blob_path, b"", 0o600);
    let snap2 = create_snapshot(
        &store,
        &fs,
        SnapshotRequest {
            reason: SnapshotReason::Manual,
            label: Some("repair"),
            now_unix: 1_766_640_301,
            if_changed: false,
            config: &cfg,
            entries: vec![reg_entry("agents/a.json", raw, 0o600, 10)],
        },
    )
    .unwrap();
    assert!(snap2.created);
    assert_eq!(snap2.new_blobs, 1);
    assert_eq!(
        store.get_blob_verified(&fs, &digest).unwrap(),
        raw.as_slice()
    );
}

#[test]
fn load_config_is_strictly_read_only_and_save_config_round_trips() {
    let fs = MockFs::new();
    let root = config_root();
    let cfg_path = rel("bak/v2/config.toml");

    // Absent file -> defaults, zero mutations.
    fs.reset_counters();
    let default_cfg = load_config(&fs, &root, &cfg_path).unwrap();
    assert_eq!(default_cfg, AppConfig::default());
    assert_eq!(fs.mutation_counts(), (0, 0, 0, 0));

    // Save custom config -> writes 0600 atomically.
    let custom = AppConfig {
        include_credentials: true,
        include_credentials_enabled_at: Some(1_766_640_000),
        debounce_seconds: 120,
        volatile_debounce_seconds: 1_200,
        symlink_policy: SymlinkPolicy::PreserveRelative,
        extra_paths: vec![".cursor/rules.md".to_owned()],
        ignore_patterns: vec!["*.tmp".to_owned()],
    };
    save_config(&fs, &root, &cfg_path, &custom).unwrap();
    assert_eq!(fs.raw_mode(&root, "bak/v2/config.toml"), Some(0o600));

    // Valid file -> exact round-trip, zero mutations.
    fs.reset_counters();
    let loaded = load_config(&fs, &root, &cfg_path).unwrap();
    assert_eq!(loaded, custom);
    assert_eq!(fs.mutation_counts(), (0, 0, 0, 0));

    // Unknown typo field rejected loudly.
    fs.seed_file(
        &root,
        "bak/v2/config.toml",
        b"include_credential = true\n",
        0o600,
    );
    assert!(matches!(
        load_config(&fs, &root, &cfg_path),
        Err(CasError::Toml { .. })
    ));
}

#[test]
fn debounce_and_if_changed_dedup_work_as_configured() {
    let fs = MockFs::new();
    let store = FlatCasStore::new(store_root());
    let cfg = AppConfig::default();

    let normal = rel(".config/opencode/opencode.json");
    let volatile = rel(".claude.json");
    assert_eq!(
        check_debounce(&normal, None, 1_000, &cfg),
        DebounceStatus::Allowed
    );
    assert!(check_debounce(&normal, Some(1_000), 1_059, &cfg).is_debounced());
    assert_eq!(
        check_debounce(&normal, Some(1_000), 1_060, &cfg),
        DebounceStatus::Allowed
    );
    assert!(check_debounce(&volatile, Some(1_000), 1_899, &cfg).is_debounced());
    assert_eq!(
        check_debounce(&volatile, Some(1_000), 1_900, &cfg),
        DebounceStatus::Allowed
    );
    assert_eq!(
        check_debounce(&volatile, Some(2_000), 1_000, &cfg),
        DebounceStatus::Allowed
    );

    let first = create_snapshot(
        &store,
        &fs,
        SnapshotRequest {
            reason: SnapshotReason::Hook,
            label: None,
            now_unix: 1_766_640_000,
            if_changed: true,
            config: &cfg,
            entries: vec![reg_entry(".claude.json", b"{\"a\":1}", 0o600, 1)],
        },
    )
    .unwrap();
    assert!(first.created);
    assert!(fs.exists(store.root(), DEBOUNCE_REL_PATH));

    let debounced = create_snapshot(
        &store,
        &fs,
        SnapshotRequest {
            reason: SnapshotReason::Hook,
            label: None,
            now_unix: 1_766_640_100,
            if_changed: true,
            config: &cfg,
            entries: vec![reg_entry(".claude.json", b"{\"a\":2}", 0o600, 2)],
        },
    )
    .unwrap();
    assert!(!debounced.created);
    assert_eq!(debounced.skipped_debounced, 1);

    let dedup = create_snapshot(
        &store,
        &fs,
        SnapshotRequest {
            reason: SnapshotReason::Manual,
            label: None,
            now_unix: 1_766_640_101,
            if_changed: true,
            config: &cfg,
            entries: vec![reg_entry(".claude.json", b"{\"a\":1}", 0o600, 1)],
        },
    )
    .unwrap();
    assert!(!dedup.created);
    assert!(dedup.deduped_snapshot);
    assert_eq!(dedup.snapshot_id, first.snapshot_id);
}

#[test]
fn list_manifests_handles_same_second_collisions_and_missing_history_read_only() {
    let fs = MockFs::new();
    let store = FlatCasStore::new(store_root());
    let cfg = AppConfig::default();

    let mut ids = Vec::new();
    for payload in [b"{\"a\":1}", b"{\"a\":2}", b"{\"a\":3}"] {
        let out = create_snapshot(
            &store,
            &fs,
            SnapshotRequest {
                reason: SnapshotReason::Manual,
                label: None,
                now_unix: 1_766_640_101,
                if_changed: false,
                config: &cfg,
                entries: vec![reg_entry(".claude.json", payload, 0o600, 1)],
            },
        )
        .unwrap();
        ids.push(out.snapshot_id.unwrap());
    }
    assert_ne!(ids[0], ids[1]);
    assert_ne!(ids[1], ids[2]);

    fs.remove_raw(store.root(), HISTORY_REL_PATH);
    fs.reset_counters();
    let page1 = store.list_manifests(&fs, 2, None).unwrap();
    assert_eq!(page1.manifests.len(), 2);
    assert!(page1.next_cursor.is_some());
    let page2 = store
        .list_manifests(&fs, 2, page1.next_cursor.as_deref())
        .unwrap();
    assert_eq!(page2.manifests.len(), 1);
    assert!(page2.next_cursor.is_none());
    assert_eq!(fs.mutation_counts(), (0, 0, 0, 0));
}

#[test]
fn diff_masks_credentials_and_caps_payload_safely() {
    let secret_payload = b"{\"access_token\":\"super-secret-oauth-value\"}";
    let cred_diff = diff_bytes(
        &rel(".claude/.credentials.json"),
        b"old-secret",
        secret_payload,
        200,
    );
    assert!(cred_diff.redacted);
    assert!(matches!(
        cred_diff.status,
        DiffStatus::SkippedCredential { .. }
    ));
    assert_eq!(cred_diff.hunks.as_deref(), Some(mask_secret()));
    assert!(!cred_diff.hunks.as_deref().unwrap().contains("super-secret"));

    let detected_diff = diff_bytes_with_policy(
        &rel("notes/file.txt"),
        Some(b"a"),
        Some(b"secret-token-xyz"),
        &SensitivityClass::DetectedSecret {
            rule: std::borrow::Cow::Borrowed("inline-key"),
        },
        false,
        200,
    );
    assert!(detected_diff.redacted);
    assert_eq!(detected_diff.hunks.as_deref(), Some(mask_secret()));

    // Verify 64 KiB cap clips large diff without corrupting redacted marker.
    let big_before = "old line content\n".repeat(4_000);
    let big_after = "new line content\n".repeat(4_000);
    let mut files = vec![
        cred_diff,
        diff_bytes(
            &rel(".config/opencode/large.txt"),
            big_before.as_bytes(),
            big_after.as_bytes(),
            10_000,
        ),
    ];
    let clipped = cap_diff_payload(&mut files, MAX_DIFF_PAYLOAD_BYTES);
    assert!(clipped);
    assert_eq!(files[0].hunks.as_deref(), Some(mask_secret()));
    assert!(files[1].truncated);
    assert!(files[1].hunks.as_deref().unwrap().len() <= MAX_DIFF_PAYLOAD_BYTES);
}

#[test]
fn timestamp_formatting_and_live_fingerprint_are_deterministic() {
    assert_eq!(format_utc_timestamp(0).unwrap(), "19700101T000000Z");
    assert_eq!(
        format_utc_timestamp(1_709_164_800).unwrap(),
        "20240229T000000Z"
    );
    assert_eq!(
        format_rfc3339_utc(1_766_640_430).unwrap(),
        "2025-12-25T05:27:10Z"
    );
    assert!(format_utc_timestamp(-1).is_err());

    let id_a = compute_snapshot_id(1_766_640_430, b"payload-a").unwrap();
    let id_b = compute_snapshot_id(1_766_640_430, b"payload-b").unwrap();
    assert_ne!(id_a, id_b);
    assert_eq!(id_a.timestamp_utc(), "20251225T052710Z");

    let e1 = (
        rel("b.json").case_fold_key(),
        EntryKind::Regular,
        Some(sha256_bytes(b"1")),
    );
    let e2 = (
        rel("a.json").case_fold_key(),
        EntryKind::Symlink {
            target: "../shared.json".to_owned(),
        },
        None,
    );
    let fp1 = compute_live_fingerprint(&[e1.clone(), e2.clone()]);
    let fp2 = compute_live_fingerprint(&[e2, e1]);
    assert_eq!(fp1, fp2);
}

#[test]
fn manifest_json_format_v1_snapshot() {
    let manifest = StoredManifest {
        format_version: MANIFEST_FORMAT_VERSION,
        snapshot_id: compute_snapshot_id(1_766_640_430, b"canonical-test").unwrap(),
        created_at_unix: 1_766_640_430,
        reason: SnapshotReason::Manual,
        label: Some("baseline".to_owned()),
        contains_credentials: false,
        contains_rotating_auth: false,
        entries: vec![
            StoredManifestEntry {
                path: rel(".config/opencode/opencode.json"),
                kind: StoredEntryKind::Regular,
                symlink_target: None,
                size: 42,
                mtime_unix: 1_766_640_400,
                mode: 0o600,
                digest: Some(sha256_bytes(b"opencode-baseline")),
            },
            StoredManifestEntry {
                path: rel(".claude/skills/custom"),
                kind: StoredEntryKind::Symlink,
                symlink_target: Some("../../shared/custom".to_owned()),
                size: 19,
                mtime_unix: 1_766_640_401,
                mode: 0o777,
                digest: None,
            },
        ],
    };

    let json = String::from_utf8(manifest.to_canonical_json_bytes().unwrap()).unwrap();
    let reparsed = StoredManifest::from_json_bytes(json.as_bytes()).unwrap();
    assert_eq!(reparsed, manifest);

    insta::assert_snapshot!("manifest_format_v1", json);
}

proptest! {
    #[test]
    fn cas_store_round_trips_arbitrary_bytes_and_deduplicates(
        data in prop::collection::vec(any::<u8>(), 0..4096),
    ) {
        let fs = MockFs::new();
        let store = FlatCasStore::new(store_root());

        let first = store.put_blob(&fs, &data).unwrap();
        prop_assert!(first.was_new);
        let second = store.put_blob(&fs, &data).unwrap();
        prop_assert!(!second.was_new);
        prop_assert_eq!(first.digest, second.digest);

        let loaded = store.get_blob_verified(&fs, &first.digest).unwrap();
        prop_assert_eq!(loaded, data);
    }

    #[test]
    fn diff_bytes_never_panics_for_arbitrary_inputs(
        before in prop::collection::vec(any::<u8>(), 0..512),
        after in prop::collection::vec(any::<u8>(), 0..512),
        max_lines in 0usize..50,
    ) {
        let mut d = diff_bytes(&rel(".config/opencode/opencode.json"), &before, &after, max_lines);
        if before == after {
            prop_assert_eq!(d.status.clone(), DiffStatus::Unchanged);
        }
        let _ = cap_diff_payload(std::slice::from_mut(&mut d), 512);
    }
}
