//! Pure cross-OS `EnvPaths` and symlink-safe `walk_authored` tests.

use std::path::PathBuf;

use bak_core::agents::{OsPlatform, find_harness};
#[cfg(unix)]
use bak_core::error::FsError;
use bak_core::policy::{SkipDecision, classify_path, should_skip_snapshot};
#[cfg(unix)]
use bak_core::types::EntryKind;
use bak_core::types::{CanonicalRelPath, SensitivityClass};
use bak_os::paths::{EnvPaths, walk_authored};
use tempfile::TempDir;

fn env_vec(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

#[test]
fn env_paths_resolves_linux_macos_and_windows_bak_v2_roots() {
    let linux_default =
        EnvPaths::from_env_map(OsPlatform::Linux, &env_vec(&[("HOME", "/home/u")])).unwrap();
    assert_eq!(
        linux_default.config_file,
        PathBuf::from("/home/u/.config/bak/v2/config.toml")
    );
    assert_eq!(
        linux_default.store_dir,
        PathBuf::from("/home/u/.local/share/bak/v2/store")
    );
    assert_eq!(
        linux_default.state_dir,
        PathBuf::from("/home/u/.local/state/bak/v2")
    );
    assert_eq!(
        linux_default.v1_legacy_config_hint,
        PathBuf::from("/home/u/.config/bak/config.json")
    );

    let linux_xdg = EnvPaths::from_env_map(
        OsPlatform::Linux,
        &env_vec(&[
            ("HOME", "/home/u"),
            ("XDG_CONFIG_HOME", "/xdg/cfg"),
            ("XDG_DATA_HOME", "/xdg/data"),
            ("XDG_STATE_HOME", "/xdg/state"),
        ]),
    )
    .unwrap();
    assert_eq!(
        linux_xdg.config_file,
        PathBuf::from("/xdg/cfg/bak/v2/config.toml")
    );
    assert_eq!(linux_xdg.store_dir, PathBuf::from("/xdg/data/bak/v2/store"));
    assert_eq!(linux_xdg.state_dir, PathBuf::from("/xdg/state/bak/v2"));

    let mac = EnvPaths::from_env_map(OsPlatform::MacOs, &env_vec(&[("HOME", "/Users/u")])).unwrap();
    assert_eq!(
        mac.config_file,
        PathBuf::from("/Users/u/Library/Preferences/bak/v2/config.toml")
    );
    assert_eq!(
        mac.store_dir,
        PathBuf::from("/Users/u/Library/Application Support/bak/v2/store")
    );
    assert_eq!(
        mac.state_dir,
        PathBuf::from("/Users/u/Library/Application Support/bak/v2")
    );

    let win = EnvPaths::from_env_map(
        OsPlatform::Windows,
        &env_vec(&[
            ("USERPROFILE", "C:/Users/u"),
            ("APPDATA", "C:/Users/u/AppData/Roaming"),
            ("LOCALAPPDATA", "C:/Users/u/AppData/Local"),
        ]),
    )
    .unwrap();
    assert_eq!(
        win.config_file,
        PathBuf::from("C:/Users/u/AppData/Roaming")
            .join("bak")
            .join("v2")
            .join("config.toml")
    );
    assert_eq!(
        win.store_dir,
        PathBuf::from("C:/Users/u/AppData/Local")
            .join("bak")
            .join("v2")
            .join("store")
    );
}

#[test]
fn env_paths_leaves_v1_config_untouched_and_applies_harness_overrides() {
    let dir = TempDir::new().unwrap();
    let cfg = dir.path().join("config");
    let v1_dir = cfg.join("bak");
    std::fs::create_dir_all(&v1_dir).unwrap();
    let v1_file = v1_dir.join("config.json");
    std::fs::write(&v1_file, br#"{"legacy":true}"#).unwrap();

    let paths = EnvPaths::from_roots(
        OsPlatform::Linux,
        dir.path().join("home"),
        cfg,
        dir.path().join("data"),
        Some(dir.path().join("state")),
    );
    assert_eq!(paths.v1_legacy_config_hint, v1_file);
    assert_eq!(std::fs::read(&v1_file).unwrap(), br#"{"legacy":true}"#);
    assert!(!paths.config_file.exists());

    let overrides = env_vec(&[
        ("CLAUDE_CONFIG_DIR", "/custom/claude"),
        ("CODEX_HOME", "/custom/codex"),
        ("OPENCODE_CONFIG_DIR", "/custom/oc"),
        ("ANTIGRAVITY_GEMINI_DIR", "/custom/gemini"),
        ("ANTIGRAVITY_APP_DATA_DIR", "/custom/ag-cli"),
        ("PI_CODING_AGENT_DIR", "/custom/pi"),
    ]);

    assert_eq!(
        paths.resolve_harness_roots_with_slice(find_harness("claude").unwrap(), &overrides),
        vec![PathBuf::from("/custom/claude")]
    );
    assert_eq!(
        paths.resolve_harness_roots_with_slice(find_harness("codex").unwrap(), &overrides),
        vec![PathBuf::from("/custom/codex")]
    );
    assert_eq!(
        paths.resolve_harness_roots_with_slice(find_harness("opencode").unwrap(), &overrides),
        vec![PathBuf::from("/custom/oc")]
    );
    assert_eq!(
        paths.resolve_harness_roots_with_slice(find_harness("pi").unwrap(), &overrides),
        vec![PathBuf::from("/custom/pi")]
    );
    let ag =
        paths.resolve_harness_roots_with_slice(find_harness("antigravity").unwrap(), &overrides);
    assert!(ag.contains(&PathBuf::from("/custom/gemini/config")));
    assert!(ag.contains(&PathBuf::from("/custom/ag-cli")));

    let win_paths = EnvPaths::from_env_map(
        OsPlatform::Windows,
        &env_vec(&[
            ("USERPROFILE", "C:/Users/u"),
            ("APPDATA", "C:/Users/u/AppData/Roaming"),
            ("LOCALAPPDATA", "C:/Users/u/AppData/Local"),
        ]),
    )
    .unwrap();
    let win_oc = win_paths.resolve_harness_roots_with_slice(find_harness("opencode").unwrap(), &[]);
    assert_eq!(
        win_oc,
        vec![PathBuf::from("C:/Users/u").join(".config").join("opencode")]
    );
    let mac_paths =
        EnvPaths::from_env_map(OsPlatform::MacOs, &env_vec(&[("HOME", "/Users/u")])).unwrap();
    let mac_cline = mac_paths.resolve_harness_roots_with_slice(find_harness("cline").unwrap(), &[]);
    assert_eq!(
        mac_cline,
        vec![PathBuf::from(
            "/Users/u/Library/Application Support/Code/User/globalStorage/saoudrizwan.claude-dev"
        )]
    );
}

#[test]
fn walk_authored_skips_hard_skips_and_omarchy_symlinks_deterministically() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("skills/custom")).unwrap();
    std::fs::create_dir_all(root.join("worktrees/tmp")).unwrap();
    std::fs::create_dir_all(root.join("plugins/cache")).unwrap();
    std::fs::create_dir_all(root.join("plugins")).unwrap();

    std::fs::write(root.join("config.json"), b"{}").unwrap();
    std::fs::write(root.join("skills/custom/SKILL.md"), b"# skill").unwrap();
    std::fs::write(root.join("skills/custom/state.db-wal"), b"db").unwrap();
    std::fs::write(root.join("worktrees/tmp/file.txt"), b"skip").unwrap();
    std::fs::write(root.join("plugins/installed_plugins.json"), b"[]").unwrap();
    std::fs::write(root.join("plugins/cache/ignored.json"), b"{}").unwrap();
    std::fs::write(root.join("unlisted.txt"), b"nope").unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            "/usr/share/omarchy/default/agents/skills/omarchy",
            root.join("skills/omarchy"),
        )
        .unwrap();
        std::os::unix::fs::symlink("../../external-skills/mine", root.join("skills/mine-link"))
            .unwrap();
    }

    let entries = walk_authored(
        root,
        &["config.json", "skills/", "plugins/installed_plugins.json"],
        &[
            "worktrees/",
            "plugins/cache/",
            "*.db*",
            "/usr/share/omarchy/default/agents/skills/*",
        ],
    )
    .unwrap();

    let paths: Vec<&str> = entries.iter().map(|e| e.rel_path.as_str()).collect();
    #[cfg(unix)]
    assert_eq!(
        paths,
        vec![
            "config.json",
            "plugins/installed_plugins.json",
            "skills/custom/SKILL.md",
            "skills/mine-link",
        ]
    );
    #[cfg(not(unix))]
    assert_eq!(
        paths,
        vec![
            "config.json",
            "plugins/installed_plugins.json",
            "skills/custom/SKILL.md",
        ]
    );

    #[cfg(unix)]
    {
        let link = entries
            .iter()
            .find(|e| e.rel_path == CanonicalRelPath::parse("skills/mine-link").unwrap())
            .unwrap();
        assert_eq!(
            link.kind,
            EntryKind::Symlink {
                target: "../../external-skills/mine".to_owned(),
            }
        );

        let root_link_dir = TempDir::new().unwrap();
        let sym_root = root_link_dir.path().join("sym");
        std::os::unix::fs::symlink(root, &sym_root).unwrap();
        assert_eq!(
            walk_authored(&sym_root, &["config.json"], &[]),
            Err(FsError::SymlinkRefused)
        );
    }

    assert_eq!(
        walk_authored(&root.join("does-not-exist"), &["config.json"], &[]).unwrap(),
        []
    );
}

#[test]
fn cross_os_env_paths_resolve_phase1_harnesses_and_preserve_credential_exclusions() {
    let linux =
        EnvPaths::from_env_map(OsPlatform::Linux, &env_vec(&[("HOME", "/home/u")])).unwrap();
    let mac = EnvPaths::from_env_map(OsPlatform::MacOs, &env_vec(&[("HOME", "/Users/u")])).unwrap();
    let win = EnvPaths::from_env_map(
        OsPlatform::Windows,
        &env_vec(&[
            ("USERPROFILE", "C:/Users/u"),
            ("APPDATA", "C:/Users/u/AppData/Roaming"),
            ("LOCALAPPDATA", "C:/Users/u/AppData/Local"),
        ]),
    )
    .unwrap();

    let opencode = find_harness("opencode").unwrap();
    assert_eq!(
        linux.resolve_harness_roots_with_slice(opencode, &[]),
        vec![PathBuf::from("/home/u/.config/opencode")]
    );
    assert_eq!(
        mac.resolve_harness_roots_with_slice(opencode, &[]),
        vec![PathBuf::from("/Users/u/.config/opencode")]
    );
    assert_eq!(
        win.resolve_harness_roots_with_slice(opencode, &[]),
        vec![PathBuf::from("C:/Users/u").join(".config").join("opencode")]
    );

    let kilocode = find_harness("kilocode").unwrap();
    assert!(
        linux
            .resolve_harness_roots_with_slice(kilocode, &[])
            .contains(&PathBuf::from("/home/u/.kilo"))
    );
    assert!(
        mac.resolve_harness_roots_with_slice(kilocode, &[])
            .contains(&PathBuf::from("/Users/u/.kilo"))
    );
    assert!(
        win.resolve_harness_roots_with_slice(kilocode, &[])
            .contains(&PathBuf::from("C:/Users/u").join(".kilo"))
    );

    let antigravity = find_harness("antigravity").unwrap();
    assert_eq!(
        linux.resolve_harness_roots_with_slice(antigravity, &[]),
        vec![
            PathBuf::from("/home/u/.gemini/config"),
            PathBuf::from("/home/u/.gemini/antigravity-cli"),
            PathBuf::from("/home/u/.config/antigravity"),
        ]
    );
    assert_eq!(
        mac.resolve_harness_roots_with_slice(antigravity, &[]),
        vec![
            PathBuf::from("/Users/u/.gemini/config"),
            PathBuf::from("/Users/u/.gemini/antigravity-cli"),
        ]
    );
    assert_eq!(
        win.resolve_harness_roots_with_slice(antigravity, &[]),
        vec![
            PathBuf::from("C:/Users/u").join(".gemini").join("config"),
            PathBuf::from("C:/Users/u")
                .join(".gemini")
                .join("antigravity-cli"),
        ]
    );
}

#[test]
fn cross_os_policy_exclusions_block_tier0_and_tier1_secrets() {
    // Tier-0 and Tier-1 exclusions must still block secrets across Linux, macOS, and Windows path shapes.
    let tier0 = [
        ".config/omarchy/credentials/aa_key.txt",
        ".local/state/omarchy/agents/accounts/default.json",
        ".ssh/id_ed25519",
        "Library/Keychains/login.keychain-db",
        "AppData/Roaming/bak/v2/identity.txt",
    ];
    for raw in tier0 {
        let parsed = CanonicalRelPath::parse(raw).unwrap();
        assert!(
            matches!(
                classify_path(&parsed, &[]),
                SensitivityClass::AlwaysExcluded { .. }
            ),
            "tier 0 must stay AlwaysExcluded for {raw}"
        );
        assert!(
            matches!(
                should_skip_snapshot(&parsed, true),
                SkipDecision::SkipAlwaysExcluded { .. }
            ),
            "tier 0 must stay skipped even with include_credentials=true for {raw}"
        );
    }

    let tier1 = [
        ".config/antigravity/plugin-secrets.json",
        "Library/Application Support/antigravity/plugin-secrets.json",
        "AppData/Roaming/antigravity/plugin-secrets.json",
        ".config/antigravity/credential-user-scope",
        ".gemini/config/plugins/gdocs/auth.json",
        ".config/opencode/secrets/provider.key",
        ".kilo/rules/.env",
        ".claude/.credentials.json",
    ];
    for raw in tier1 {
        let parsed = CanonicalRelPath::parse(raw).unwrap();
        assert!(
            matches!(
                classify_path(&parsed, &[]),
                SensitivityClass::CredentialFile { .. }
            ),
            "tier 1 must stay CredentialFile for {raw}"
        );
        assert!(
            matches!(
                should_skip_snapshot(&parsed, false),
                SkipDecision::SkipCredential { .. }
            ),
            "tier 1 must stay skipped when include_credentials=false for {raw}"
        );
    }
}

#[test]
fn cursor_skips_omarchy_stock_symlinks_and_kilocode_includes_rules_dir() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    std::fs::create_dir_all(root.join("rules")).unwrap();
    std::fs::write(root.join("rules/team.md"), b"# rules").unwrap();
    std::fs::create_dir_all(root.join("log")).unwrap();
    std::fs::write(root.join("log/runtime.log"), b"log").unwrap();

    let kilo = find_harness("kilocode").unwrap();
    let kilo_entries = walk_authored(root, kilo.authored_includes, kilo.hard_skips).unwrap();
    let kilo_paths: Vec<&str> = kilo_entries.iter().map(|e| e.rel_path.as_str()).collect();
    assert_eq!(kilo_paths, vec!["rules/team.md"]);

    #[cfg(unix)]
    {
        let cursor_dir = TempDir::new().unwrap();
        let cursor_root = cursor_dir.path();
        std::fs::create_dir_all(cursor_root.join("skills/custom")).unwrap();
        std::fs::write(cursor_root.join("skills/custom/SKILL.md"), b"# custom").unwrap();
        std::os::unix::fs::symlink(
            "/usr/share/omarchy/default/agents/skills/omarchy",
            cursor_root.join("skills/omarchy"),
        )
        .unwrap();

        let cursor = find_harness("cursor").unwrap();
        let cursor_entries =
            walk_authored(cursor_root, cursor.authored_includes, cursor.hard_skips).unwrap();
        let cursor_paths: Vec<&str> = cursor_entries.iter().map(|e| e.rel_path.as_str()).collect();
        assert_eq!(cursor_paths, vec!["skills/custom/SKILL.md"]);
    }
}
