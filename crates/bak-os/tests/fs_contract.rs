//! Shared `SafeFs` contract suite executed against both `MemoryFs` and real `OsFs`.

#![expect(
    clippy::unwrap_used,
    reason = "integration test contract helpers assert directly on Result values"
)]

use std::collections::BTreeMap;

use bak_core::error::FsError;
use bak_core::ports::{SafeFs, ScheduleInterval, ScheduleStatus, Scheduler};
use bak_core::types::{CanonicalRelPath, CaseFoldKey, EntryKind, ProfileSlug, VerifiedRoot};
use bak_os::test_util::{FakeScheduler, MemoryFs, SchedulerCall, TestEnv};
use bak_os::{OsFs, WindowsAclStatus, inspect_private_dir_acl};
use tempfile::TempDir;

fn rel(raw: &str) -> CanonicalRelPath {
    CanonicalRelPath::parse(raw).unwrap()
}

fn assert_atomic_write_read_overwrite(fs: &impl SafeFs, root: &VerifiedRoot) {
    let path = rel("nested/config.json");
    fs.write_atomic(root, &path, br#"{"v":1}"#, 0o600).unwrap();
    assert_eq!(fs.read_file(root, &path).unwrap(), br#"{"v":1}"#);

    let meta = fs.metadata(root, &path).unwrap();
    assert_eq!(meta.kind, EntryKind::Regular);
    assert_eq!(meta.size, 7);

    fs.write_atomic(root, &path, br#"{"v":2,"ok":true}"#, 0o600)
        .unwrap();
    assert_eq!(fs.read_file(root, &path).unwrap(), br#"{"v":2,"ok":true}"#);

    fs.write_atomic(root, &rel("public.txt"), b"hello", 0o644)
        .unwrap();
    assert_eq!(fs.read_file(root, &rel("public.txt")).unwrap(), b"hello");
}

fn assert_private_dir_and_listing(fs: &impl SafeFs, root: &VerifiedRoot) {
    let dir = rel("private/sub");
    fs.ensure_private_dir(root, Some(&dir)).unwrap();
    fs.write_atomic(root, &rel("private/sub/b.txt"), b"b", 0o600)
        .unwrap();
    fs.write_atomic(root, &rel("private/sub/a.txt"), b"a", 0o600)
        .unwrap();

    let entries = fs.list_dir(root, Some(&dir)).unwrap();
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["a.txt", "b.txt"]);
    assert!(entries.iter().all(|e| !e.is_dir && !e.is_symlink));

    let root_entries = fs.list_dir(root, None).unwrap();
    assert!(root_entries.iter().any(|e| e.name == "private" && e.is_dir));
}

fn assert_symlink_safety_and_broken_listing(fs: &impl SafeFs, root: &VerifiedRoot) {
    let link = rel("links/broken");
    fs.create_symlink_relative(root, &link, "../missing.txt")
        .unwrap();

    assert_eq!(fs.read_link(root, &link).unwrap(), "../missing.txt");
    assert_eq!(fs.read_file(root, &link), Err(FsError::SymlinkRefused));

    let meta = fs.metadata(root, &link).unwrap();
    assert_eq!(
        meta.kind,
        EntryKind::Symlink {
            target: "../missing.txt".to_owned(),
        }
    );

    let entries = fs.list_dir(root, Some(&rel("links"))).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "broken");
    assert!(entries[0].is_symlink);
    assert!(!entries[0].is_dir);

    assert_eq!(
        fs.create_symlink_relative(root, &rel("links/escape"), "../../outside.txt"),
        Err(FsError::SymlinkRefused)
    );
    assert_eq!(
        fs.create_symlink_relative(root, &rel("links/abs"), "/etc/passwd"),
        Err(FsError::SymlinkRefused)
    );
    assert_eq!(
        fs.create_symlink_relative(root, &rel("links/drive"), r"C:\Windows\win.ini"),
        Err(FsError::SymlinkRefused)
    );
}

fn assert_lock_contention_and_drop(fs: &impl SafeFs, root: &VerifiedRoot) {
    let lock_path = rel("locks/snapshot.lock");
    let guard = fs.try_lock_exclusive(root, &lock_path).unwrap();
    assert_eq!(
        fs.try_lock_exclusive(root, &lock_path).unwrap_err(),
        FsError::WouldBlock
    );
    drop(guard);

    let reacquired = fs.try_lock_exclusive(root, &lock_path).unwrap();
    drop(reacquired);
}

fn assert_remove_file_refuses_dirs_and_parent_symlinks(fs: &impl SafeFs, root: &VerifiedRoot) {
    let dir = rel("keepdir");
    fs.ensure_private_dir(root, Some(&dir)).unwrap();
    assert!(fs.remove_file(root, &dir).is_err());

    let file = rel("keepdir/temp.txt");
    fs.write_atomic(root, &file, b"bye", 0o600).unwrap();
    fs.remove_file(root, &file).unwrap();
    assert_eq!(fs.read_file(root, &file), Err(FsError::NotFound));

    fs.create_symlink_relative(root, &rel("dirlink"), "keepdir")
        .unwrap();
    assert_eq!(
        fs.remove_file(root, &rel("dirlink/nested.txt")),
        Err(FsError::SymlinkRefused)
    );
    assert_eq!(
        fs.read_file(root, &rel("dirlink/nested.txt")),
        Err(FsError::SymlinkRefused)
    );
    assert!(matches!(
        fs.write_atomic(root, &rel("dirlink/nested.txt"), b"x", 0o600),
        Err(FsError::SymlinkRefused)
    ));
}

#[test]
fn memory_fs_passes_shared_safe_fs_contract() {
    let fs = MemoryFs::new();
    let root = MemoryFs::root().unwrap();

    assert_atomic_write_read_overwrite(&fs, &root);
    assert_private_dir_and_listing(&fs, &root);
    assert_symlink_safety_and_broken_listing(&fs, &root);
    assert_lock_contention_and_drop(&fs, &root);
    assert_remove_file_refuses_dirs_and_parent_symlinks(&fs, &root);
}

#[test]
fn os_fs_passes_shared_safe_fs_contract() {
    let temp = TempDir::new().unwrap();
    let root = OsFs::verify_root(temp.path()).unwrap();
    let fs = OsFs::new();

    assert_atomic_write_read_overwrite(&fs, &root);
    assert_private_dir_and_listing(&fs, &root);
    #[cfg(unix)]
    assert_symlink_safety_and_broken_listing(&fs, &root);
    assert_lock_contention_and_drop(&fs, &root);
    #[cfg(unix)]
    assert_remove_file_refuses_dirs_and_parent_symlinks(&fs, &root);
}

#[cfg(unix)]
#[test]
fn os_fs_enforces_unix_permissions_and_rejects_escape_symlinks() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let root_dir = TempDir::new().unwrap();
    let outside_dir = TempDir::new().unwrap();
    let outside_file = outside_dir.path().join("secret.txt");
    std::fs::write(&outside_file, b"top-secret").unwrap();

    let root = OsFs::verify_root(root_dir.path()).unwrap();
    let fs = OsFs::new();

    let priv_dir = rel("vault");
    fs.ensure_private_dir(&root, Some(&priv_dir)).unwrap();
    let dir_mode = std::fs::symlink_metadata(root_dir.path().join("vault"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);

    let secret = rel("vault/data.json");
    fs.write_atomic(&root, &secret, b"{}", 0o600).unwrap();
    let file_mode = std::fs::symlink_metadata(root_dir.path().join("vault/data.json"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(file_mode, 0o600);

    // Symlink pointing outside root must be refused on traversal and never delete target.
    symlink(outside_dir.path(), root_dir.path().join("escape_dir")).unwrap();
    assert_eq!(
        fs.read_file(&root, &rel("escape_dir/secret.txt")),
        Err(FsError::SymlinkRefused)
    );
    assert_eq!(
        fs.write_atomic(&root, &rel("escape_dir/secret.txt"), b"overwrite", 0o600),
        Err(FsError::SymlinkRefused)
    );
    assert_eq!(
        fs.remove_file(&root, &rel("escape_dir/secret.txt")),
        Err(FsError::SymlinkRefused)
    );
    assert_eq!(std::fs::read(&outside_file).unwrap(), b"top-secret");

    // Removing a direct symlink leaf removes only the link, never the outside target.
    symlink(&outside_file, root_dir.path().join("escape_link")).unwrap();
    fs.remove_file(&root, &rel("escape_link")).unwrap();
    assert!(!root_dir.path().join("escape_link").exists());
    assert_eq!(std::fs::read(&outside_file).unwrap(), b"top-secret");

    // verify_root rejects regular files.
    assert!(OsFs::verify_root(&outside_file).is_err());
}

#[cfg(unix)]
#[test]
fn inspect_private_dir_acl_reports_unsupported_on_unix() {
    let temp = TempDir::new().unwrap();
    assert_eq!(
        inspect_private_dir_acl(temp.path()).unwrap(),
        WindowsAclStatus::Unsupported
    );
}

#[cfg(windows)]
#[test]
fn os_fs_hardens_and_verifies_windows_protected_dacl() {
    let temp = TempDir::new().unwrap();
    let root = OsFs::verify_root(temp.path()).unwrap();
    let fs = OsFs::new();

    // Fresh TempDir inherits parent %TEMP% ACLs rather than a protected user-SID-only DACL.
    assert_eq!(
        inspect_private_dir_acl(temp.path()).unwrap(),
        WindowsAclStatus::UnprotectedOrBroad
    );

    let vault = temp.path().join("vault");
    fs.ensure_private_dir(&root, Some(&rel("vault"))).unwrap();
    assert_eq!(
        inspect_private_dir_acl(&vault).unwrap(),
        WindowsAclStatus::ProtectedUserSidOnly
    );

    // Confirm files remain readable/writable under the hardened inheritable ACE.
    fs.write_atomic(&root, &rel("vault/secret.json"), b"{}", 0o600)
        .unwrap();
    assert_eq!(
        fs.read_file(&root, &rel("vault/secret.json")).unwrap(),
        b"{}"
    );

    // Hardening an existing root directory replaces inherited grants in place.
    fs.ensure_private_dir(&root, None).unwrap();
    assert_eq!(
        inspect_private_dir_acl(temp.path()).unwrap(),
        WindowsAclStatus::ProtectedUserSidOnly
    );

    // Non-directory targets are rejected.
    assert!(inspect_private_dir_acl(&vault.join("secret.json")).is_err());
}

#[cfg(windows)]
#[test]
fn os_fs_rejects_broad_or_deny_aces_on_windows_temp_dirs() {
    use std::process::Command;

    let temp = TempDir::new().unwrap();
    let root = OsFs::verify_root(temp.path()).unwrap();
    let fs = OsFs::new();

    for (name, args) in [
        ("everyone", ["/grant", "*S-1-1-0:(OI)(CI)R"]),
        ("users", ["/grant", "*S-1-5-32-545:(OI)(CI)R"]),
        // Deny ANONYMOUS LOGON rather than Everyone so TempDir drop can always clean up.
        ("deny_anon", ["/deny", "*S-1-5-7:(OI)(CI)R"]),
    ] {
        let dir_rel = rel(name);
        let dir_path = temp.path().join(name);
        fs.ensure_private_dir(&root, Some(&dir_rel)).unwrap();
        assert_eq!(
            inspect_private_dir_acl(&dir_path).unwrap(),
            WindowsAclStatus::ProtectedUserSidOnly
        );

        let output = Command::new("icacls")
            .arg(&dir_path)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "icacls failed for {name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            inspect_private_dir_acl(&dir_path).unwrap(),
            WindowsAclStatus::UnprotectedOrBroad,
            "expected UnprotectedOrBroad for {name}"
        );

        // Re-running ensure_private_dir strips unexpected grants and restores protection.
        fs.ensure_private_dir(&root, Some(&dir_rel)).unwrap();
        assert_eq!(
            inspect_private_dir_acl(&dir_path).unwrap(),
            WindowsAclStatus::ProtectedUserSidOnly
        );
    }
}

#[test]
fn case_fold_collision_detection_works_on_memory_fs_and_os_fs() {
    let mem = MemoryFs::new();
    let mem_root = MemoryFs::root().unwrap();
    mem.set_reject_case_collisions(true);
    mem.write_atomic(&mem_root, &rel("Settings.json"), b"a", 0o600)
        .unwrap();
    assert!(matches!(
        mem.write_atomic(&mem_root, &rel("settings.json"), b"b", 0o600),
        Err(FsError::Io { .. })
    ));

    let temp = TempDir::new().unwrap();
    let root = OsFs::verify_root(temp.path()).unwrap();
    let fs = OsFs::new();
    fs.write_atomic(&root, &rel("Settings.json"), b"a", 0o600)
        .unwrap();
    fs.write_atomic(&root, &rel("settings.json"), b"b", 0o600)
        .unwrap();
    let entries = fs.list_dir(&root, None).unwrap();
    let mut grouped: BTreeMap<CaseFoldKey, Vec<String>> = BTreeMap::new();
    for entry in entries {
        let key = rel(&entry.name).case_fold_key();
        grouped.entry(key).or_default().push(entry.name);
    }
    let key = rel("settings.json").case_fold_key();
    let names = grouped.get(&key).unwrap();
    assert_ne!(names.len(), 0);
    #[cfg(target_os = "linux")]
    assert_eq!(names.len(), 2);
}

#[test]
fn memory_fs_supports_fault_injection_and_unsupported_symlink_simulation() {
    let fs = MemoryFs::new();
    let root = MemoryFs::root().unwrap();
    fs.fail_on_nth_write(2);
    fs.write_atomic(&root, &rel("first.txt"), b"1", 0o600)
        .unwrap();
    assert!(matches!(
        fs.write_atomic(&root, &rel("second.txt"), b"2", 0o600),
        Err(FsError::Io { .. })
    ));
    fs.write_atomic(&root, &rel("third.txt"), b"3", 0o600)
        .unwrap();

    fs.set_force_lock_busy(true);
    assert_eq!(
        fs.try_lock_exclusive(&root, &rel("a.lock")).unwrap_err(),
        FsError::WouldBlock
    );

    fs.set_simulate_unsupported_symlinks(true);
    assert_eq!(
        fs.create_symlink_relative(&root, &rel("lnk"), "first.txt"),
        Err(FsError::Unsupported)
    );
}

#[test]
fn test_env_and_fake_scheduler_remain_isolated() {
    let env = TestEnv::new().unwrap();
    assert!(env.paths.config_file.ends_with("bak/v2/config.toml"));
    assert!(env.paths.store_dir.ends_with("bak/v2/store"));
    assert!(env.paths.state_dir.ends_with("bak/v2"));
    assert!(env.paths.v1_legacy_config_hint.ends_with("bak/config.json"));

    env.fs
        .write_atomic(&env.store_root, &rel("index.json"), b"{}", 0o600)
        .unwrap();
    assert_eq!(
        env.fs
            .read_file(&env.store_root, &rel("index.json"))
            .unwrap(),
        b"{}"
    );

    let slug = ProfileSlug::parse("default").unwrap();
    assert_eq!(
        env.scheduler.status(&slug).unwrap(),
        ScheduleStatus::NotInstalled
    );
    env.scheduler
        .install(&slug, ScheduleInterval::Hourly, "/usr/bin/bak")
        .unwrap();
    assert_eq!(
        env.scheduler.status(&slug).unwrap(),
        ScheduleStatus::Installed {
            enabled: true,
            interval: Some(ScheduleInterval::Hourly),
        }
    );
    env.scheduler.remove(&slug).unwrap();

    let calls = env.scheduler.calls();
    assert_eq!(calls.len(), 4);
    assert!(matches!(calls[1], SchedulerCall::Install { .. }));
    assert!(matches!(calls[3], SchedulerCall::Remove { .. }));

    let failing = FakeScheduler::new();
    failing.fail_next(bak_core::error::SchedulerError::Unsupported);
    assert_eq!(
        failing.remove(&slug),
        Err(bak_core::error::SchedulerError::Unsupported)
    );
}

#[test]
fn os_fs_read_file_bounded_and_publish_no_clobber_enforce_limits_and_exclusivity() {
    let temp = TempDir::new().unwrap();
    let root = OsFs::verify_root(temp.path()).unwrap();
    let fs = OsFs::new();

    let ok_path = rel("small.txt");
    fs.write_atomic(&root, &ok_path, b"hello", 0o600).unwrap();
    assert_eq!(fs.read_file_bounded(&root, &ok_path, 5).unwrap(), b"hello");
    assert!(fs.read_file_bounded(&root, &ok_path, 4).is_err());

    let src = rel("stage.age");
    let dst = rel("final.age");
    let other = rel("other.age");
    fs.write_atomic(&root, &src, b"ciphertext-1", 0o600)
        .unwrap();
    fs.write_atomic(&root, &other, b"ciphertext-2", 0o600)
        .unwrap();
    assert!(fs.publish_no_clobber(&root, &src, &dst).unwrap());
    assert!(!fs.publish_no_clobber(&root, &other, &dst).unwrap());
    assert_eq!(fs.read_file(&root, &dst).unwrap(), b"ciphertext-1");
}
