//! Embedded static registry of verified AI coding agent harnesses.

/// Supported desktop operating systems for root resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OsPlatform {
    /// Linux (XDG Base Directory layout).
    Linux,
    /// macOS (POSIX home plus Application Support layout).
    MacOs,
    /// Windows (`%USERPROFILE%` and `%APPDATA%` layout).
    Windows,
}

/// Base directory category from which a harness relative root is resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RootKind {
    /// User home directory (`~`, `%USERPROFILE%`).
    Home,
    /// OS configuration root (`XDG_CONFIG_HOME`, `~/Library/Application Support`, `%APPDATA%`).
    Config,
    /// OS data root (`XDG_DATA_HOME`, `~/Library/Application Support`, `%LOCALAPPDATA%`).
    Data,
    /// VS Code `User/globalStorage` directory.
    VsCodeGlobalStorage,
}

/// Platform-specific root mapping for a harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HarnessRoot {
    /// Target operating system.
    pub platform: OsPlatform,
    /// Base root category.
    pub kind: RootKind,
    /// Normalized `/`-separated relative path beneath `kind`.
    pub rel_path: &'static str,
}

/// Static specification of a supported harness's config surface and exclusions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HarnessSpec {
    /// Canonical lowercase harness identifier.
    pub id: &'static str,
    /// Platform-specific root locations.
    pub roots: &'static [HarnessRoot],
    /// Environment variable names that override default roots.
    pub env_overrides: &'static [&'static str],
    /// Allowlisted user-authored files and directories relative to the harness root.
    pub authored_includes: &'static [&'static str],
    /// Hard-skipped runtime, stock, cache, or collision-zone paths.
    pub hard_skips: &'static [&'static str],
    /// Files requiring extended volatile debounce.
    pub volatile_files: &'static [&'static str],
}

impl HarnessSpec {
    /// Iterates over all roots defined for `platform`.
    pub fn roots_for(&self, platform: OsPlatform) -> impl Iterator<Item = &HarnessRoot> {
        self.roots
            .iter()
            .filter(move |root| root.platform == platform)
    }
}

const fn root(platform: OsPlatform, kind: RootKind, rel_path: &'static str) -> HarnessRoot {
    HarnessRoot {
        platform,
        kind,
        rel_path,
    }
}

const ANTIGRAVITY_ROOTS: &[HarnessRoot] = &[
    root(OsPlatform::Linux, RootKind::Home, ".gemini/config"),
    root(OsPlatform::MacOs, RootKind::Home, ".gemini/config"),
    root(OsPlatform::Windows, RootKind::Home, ".gemini/config"),
    root(OsPlatform::Linux, RootKind::Home, ".gemini/antigravity-cli"),
    root(OsPlatform::MacOs, RootKind::Home, ".gemini/antigravity-cli"),
    root(
        OsPlatform::Windows,
        RootKind::Home,
        ".gemini/antigravity-cli",
    ),
    root(OsPlatform::Linux, RootKind::Config, "antigravity"),
];

const GEMINI_ROOTS: &[HarnessRoot] = &[
    root(OsPlatform::Linux, RootKind::Home, ".gemini"),
    root(OsPlatform::MacOs, RootKind::Home, ".gemini"),
    root(OsPlatform::Windows, RootKind::Home, ".gemini"),
];

const CLAUDE_ROOTS: &[HarnessRoot] = &[
    root(OsPlatform::Linux, RootKind::Home, ".claude"),
    root(OsPlatform::MacOs, RootKind::Home, ".claude"),
    root(OsPlatform::Windows, RootKind::Home, ".claude"),
];

const CODEX_ROOTS: &[HarnessRoot] = &[
    root(OsPlatform::Linux, RootKind::Home, ".codex"),
    root(OsPlatform::MacOs, RootKind::Home, ".codex"),
    root(OsPlatform::Windows, RootKind::Home, ".codex"),
];

// OpenCode uses XDG-style `~/.config/opencode` on macOS and Windows too
// (see `anomalyco/opencode` `packages/util/src/global-roots.ts`).
const OPENCODE_ROOTS: &[HarnessRoot] = &[
    root(OsPlatform::Linux, RootKind::Config, "opencode"),
    root(OsPlatform::MacOs, RootKind::Home, ".config/opencode"),
    root(OsPlatform::Windows, RootKind::Home, ".config/opencode"),
];

const AGENTS_ROOTS: &[HarnessRoot] = &[
    root(OsPlatform::Linux, RootKind::Home, ".agents"),
    root(OsPlatform::MacOs, RootKind::Home, ".agents"),
    root(OsPlatform::Windows, RootKind::Home, ".agents"),
];

const PI_ROOTS: &[HarnessRoot] = &[
    root(OsPlatform::Linux, RootKind::Home, ".pi/agent"),
    root(OsPlatform::MacOs, RootKind::Home, ".pi/agent"),
    root(OsPlatform::Windows, RootKind::Home, ".pi/agent"),
];

const CURSOR_ROOTS: &[HarnessRoot] = &[
    root(OsPlatform::Linux, RootKind::Home, ".cursor"),
    root(OsPlatform::MacOs, RootKind::Home, ".cursor"),
    root(OsPlatform::Windows, RootKind::Home, ".cursor"),
];

const WINDSURF_ROOTS: &[HarnessRoot] = &[
    root(OsPlatform::Linux, RootKind::Home, ".codeium/windsurf"),
    root(OsPlatform::MacOs, RootKind::Home, ".codeium/windsurf"),
    root(OsPlatform::Windows, RootKind::Home, ".codeium/windsurf"),
];

const KILOCODE_ROOTS: &[HarnessRoot] = &[
    root(OsPlatform::Linux, RootKind::Config, "kilo"),
    root(OsPlatform::MacOs, RootKind::Config, "kilo"),
    root(OsPlatform::Windows, RootKind::Config, "kilo"),
    root(OsPlatform::Linux, RootKind::Home, ".kilo"),
    root(OsPlatform::MacOs, RootKind::Home, ".kilo"),
    root(OsPlatform::Windows, RootKind::Home, ".kilo"),
    root(
        OsPlatform::Linux,
        RootKind::VsCodeGlobalStorage,
        "kilocode.kilo-code",
    ),
    root(
        OsPlatform::MacOs,
        RootKind::VsCodeGlobalStorage,
        "kilocode.kilo-code",
    ),
    root(
        OsPlatform::Windows,
        RootKind::VsCodeGlobalStorage,
        "kilocode.kilo-code",
    ),
];

const CLINE_ROOTS: &[HarnessRoot] = &[
    root(
        OsPlatform::Linux,
        RootKind::VsCodeGlobalStorage,
        "saoudrizwan.claude-dev",
    ),
    root(
        OsPlatform::MacOs,
        RootKind::VsCodeGlobalStorage,
        "saoudrizwan.claude-dev",
    ),
    root(
        OsPlatform::Windows,
        RootKind::VsCodeGlobalStorage,
        "saoudrizwan.claude-dev",
    ),
];

const ROOCODE_ROOTS: &[HarnessRoot] = &[
    root(
        OsPlatform::Linux,
        RootKind::VsCodeGlobalStorage,
        "rooveterinaryinc.roo-cline",
    ),
    root(
        OsPlatform::MacOs,
        RootKind::VsCodeGlobalStorage,
        "rooveterinaryinc.roo-cline",
    ),
    root(
        OsPlatform::Windows,
        RootKind::VsCodeGlobalStorage,
        "rooveterinaryinc.roo-cline",
    ),
];

const KIRO_ROOTS: &[HarnessRoot] = &[
    root(OsPlatform::Linux, RootKind::Home, ".kiro"),
    root(OsPlatform::MacOs, RootKind::Home, ".kiro"),
    root(OsPlatform::Windows, RootKind::Home, ".kiro"),
];

const OMARCHY_ROOTS: &[HarnessRoot] = &[root(OsPlatform::Linux, RootKind::Config, "omarchy")];

const BAK_ROOTS: &[HarnessRoot] = &[
    root(OsPlatform::Linux, RootKind::Config, "bak/v2"),
    root(OsPlatform::MacOs, RootKind::Config, "bak/v2"),
    root(OsPlatform::Windows, RootKind::Config, "bak/v2"),
];

/// Complete built-in table of verified AI coding agent harnesses.
pub const HARNESS_SPECS: &[HarnessSpec] = &[
    HarnessSpec {
        id: "antigravity",
        roots: ANTIGRAVITY_ROOTS,
        env_overrides: &[
            "ANTIGRAVITY_GEMINI_DIR",
            "ANTIGRAVITY_APP_DATA_DIR",
            "ANTIGRAVITY_CREDENTIAL_SCOPE",
        ],
        authored_includes: &[
            "config.json",
            "mcp_config.json",
            "hooks.json",
            "rules/",
            "skills/",
            "agents/",
            "plugins/",
            "projects/",
            "gentle-ai/",
            "skills.json",
            "plugins.json",
            "settings.json",
            "keybindings.json",
        ],
        hard_skips: &[
            "worktrees/",
            "brain/",
            "conversations/",
            "antigravity/",
            "antigravity-ide/",
            "node_modules/",
            ".git/",
            "bin/",
            "builtin/",
            "plugin_bin/",
            "plugin_cli_shims/",
            "plugin_data/",
            "media_cas/",
            "annotations/",
            "implicit/",
            "presence/",
            "log/",
            "cache/",
            "crashes/",
            "updater/",
            "knowledge/",
            "scratch/",
            "history.jsonl",
            "*.db*",
            "*.pb*",
            "/usr/share/omarchy/default/agents/skills/*",
        ],
        volatile_files: &[],
    },
    HarnessSpec {
        id: "gemini",
        roots: GEMINI_ROOTS,
        env_overrides: &["GEMINI_CLI_HOME"],
        authored_includes: &[
            "settings.json",
            "GEMINI.md",
            "system.md",
            "commands/",
            "skills/",
            "trustedFolders.json",
            "projects.json",
        ],
        hard_skips: &[
            "config/",
            "antigravity-cli/",
            "antigravity/",
            "antigravity-ide/",
            "antigravity-unified-session",
            "cache/",
            "history/",
            "tmp/",
            "extensions/",
            "installation_id",
            "state.json",
            "state.json.bak",
            "*.db*",
            "*.pb*",
            ".git/",
            "node_modules/",
            "/usr/share/omarchy/default/agents/skills/*",
        ],
        volatile_files: &[],
    },
    HarnessSpec {
        id: "claude",
        roots: CLAUDE_ROOTS,
        env_overrides: &["CLAUDE_CONFIG_DIR"],
        authored_includes: &[
            "settings.json",
            "settings.local.json",
            "keybindings.json",
            "CLAUDE.md",
            "rules/",
            "agents/",
            "commands/",
            "hooks/",
            "output-styles/",
            "themes/",
            "skills/",
            "plugins/installed_plugins.json",
            "plugins/known_marketplaces.json",
            "rm-guard/",
            "mcp/",
            "plans/",
        ],
        hard_skips: &[
            "projects/",
            "backups/",
            "cache/",
            "debug/",
            "file-history/",
            "paste-cache/",
            "session-env/",
            "sessions/",
            "shell-snapshots/",
            "state/",
            "telemetry/",
            "chrome/",
            "plugins/cache/",
            "plugins/marketplaces/",
            "plugins/data/",
            "plugins/store/",
            "plugins/synced/",
            "plugins/plugin-directory-cache-v2.json",
            "skills/synced/",
            "history.jsonl",
            "mcp-needs-auth-cache.json",
            ".last-cleanup",
            ".git/",
            "node_modules/",
            "/usr/share/omarchy/default/agents/skills/*",
        ],
        volatile_files: &[".claude.json"],
    },
    HarnessSpec {
        id: "codex",
        roots: CODEX_ROOTS,
        env_overrides: &["CODEX_HOME"],
        authored_includes: &[
            "config.toml",
            "AGENTS.md",
            "agents/",
            "rules/",
            "hooks.json",
            // Deprecated (#15076) and removed (#16115) in openai/codex; kept for unmigrated legacy files.
            "prompts/",
            "skills/",
            "engram-instructions.md",
            "engram-compact-prompt.md",
            "herdr-agent-state.sh",
            "gentle-ai/",
        ],
        hard_skips: &[
            "packages/",
            "sessions/",
            "cache/",
            "plugins/cache/",
            "plugins/.remote-plugin-install-staging/",
            "skills/.system/",
            "attachments/",
            "generated_images/",
            "backups_archive/",
            "app-server-control/",
            "app-server-daemon/",
            "log/",
            "shell_snapshots/",
            "thread-writer-locks/",
            "tui-thread-reference-capabilities/",
            "mcp-oauth-locks/",
            ".tmp/",
            "tmp/",
            "history.jsonl",
            "session_index.jsonl*",
            "models_cache.json",
            "installation_id",
            "version.json",
            "*.db*",
            "*.sqlite*",
            "*.pb*",
            "*.lock",
            ".git/",
            "node_modules/",
            "/usr/share/omarchy/default/agents/skills/*",
        ],
        volatile_files: &[],
    },
    HarnessSpec {
        id: "opencode",
        roots: OPENCODE_ROOTS,
        env_overrides: &["OPENCODE_CONFIG_DIR", "OPENCODE_CONFIG", "XDG_CONFIG_HOME"],
        authored_includes: &[
            "opencode.json",
            "opencode.jsonc",
            "cli.json",
            "tui.json",
            "service.json",
            "themes/",
            "AGENTS.md",
            "agents/",
            "commands/",
            "plugins/",
            "tui-plugins/",
            "skills/",
            "package.json",
            "package-lock.json",
            "bun.lock",
            "opencode-quota/",
        ],
        hard_skips: &[
            "opencode.db",
            "*.db*",
            "*.pb*",
            "node_modules/",
            ".git/",
            "secrets/",
            "__pycache__/",
            "commandcode-plan-probe.json",
            "log/",
            "repos/",
            "snapshot/",
            "storage/",
            "tool-output/",
        ],
        volatile_files: &[],
    },
    HarnessSpec {
        id: "agents",
        roots: AGENTS_ROOTS,
        env_overrides: &[],
        authored_includes: &["skills/", ".skill-lock.json", "archive-skills/"],
        hard_skips: &[
            ".git/",
            "node_modules/",
            "/usr/share/omarchy/default/agents/skills/*",
        ],
        volatile_files: &[],
    },
    HarnessSpec {
        id: "pi",
        roots: PI_ROOTS,
        env_overrides: &["PI_CODING_AGENT_DIR"],
        authored_includes: &[
            "settings.json",
            "models.json",
            "mcp.json",
            "keybindings.json",
            "AGENTS.md",
            "CLAUDE.md",
            "SYSTEM.md",
            "APPEND_SYSTEM.md",
            "extensions/",
            "skills/",
            "prompts/",
            "themes/",
            "agents/",
            "chains/",
            "npm/package.json",
            "npm/package-lock.json",
        ],
        hard_skips: &[
            "npm/node_modules/",
            "node_modules/",
            ".git/",
            "sessions/",
            "intercom/",
            "pi-pretty/",
            "mcp-cache.json",
            "models-store.json",
            "mcp-oauth/",
            "*.db*",
            "*.sqlite*",
            "*.pb*",
            "/usr/share/omarchy/default/agents/skills/*",
            "/usr/share/omarchy/default/agents/pi",
        ],
        volatile_files: &[],
    },
    HarnessSpec {
        id: "cursor",
        roots: CURSOR_ROOTS,
        env_overrides: &[],
        authored_includes: &["mcp.json", "cli-config.json", "hooks.json", "skills/"],
        hard_skips: &[
            "projects/",
            "cache/",
            "node_modules/",
            ".git/",
            "/usr/share/omarchy/default/agents/skills/*",
        ],
        volatile_files: &[],
    },
    HarnessSpec {
        id: "windsurf",
        roots: WINDSURF_ROOTS,
        env_overrides: &[],
        authored_includes: &["mcp_config.json", "memories/", "skills/"],
        hard_skips: &["cache/", "node_modules/", ".git/"],
        volatile_files: &[],
    },
    HarnessSpec {
        id: "kilocode",
        roots: KILOCODE_ROOTS,
        env_overrides: &["XDG_CONFIG_HOME"],
        authored_includes: &[
            "kilo.jsonc",
            "kilo.json",
            "rules/",
            "settings/mcp_settings.json",
        ],
        hard_skips: &["log/", "repos/", "node_modules/", ".git/"],
        volatile_files: &[],
    },
    HarnessSpec {
        id: "cline",
        roots: CLINE_ROOTS,
        env_overrides: &[],
        authored_includes: &["settings/cline_mcp_settings.json"],
        hard_skips: &["tasks/", "cache/", "*.db*"],
        volatile_files: &[],
    },
    HarnessSpec {
        id: "roocode",
        roots: ROOCODE_ROOTS,
        env_overrides: &[],
        authored_includes: &["settings/mcp_settings.json"],
        hard_skips: &["tasks/", "cache/", "*.db*"],
        volatile_files: &[],
    },
    HarnessSpec {
        id: "kiro",
        roots: KIRO_ROOTS,
        env_overrides: &[],
        authored_includes: &["steering/", "agents/", "settings/mcp.json", "specs/"],
        hard_skips: &["cache/", "node_modules/", ".git/", "*.db*"],
        volatile_files: &[],
    },
    HarnessSpec {
        id: "omarchy",
        roots: OMARCHY_ROOTS,
        env_overrides: &["OMARCHY_PATH", "XDG_CONFIG_HOME"],
        authored_includes: &[
            "shell.json",
            "audio-rules.json",
            "calendar-sync.json",
            "hooks/",
            "extensions/",
            "branding/",
            "defaults/",
            "themes/",
            "plugins/",
        ],
        hard_skips: &[
            "credentials/",
            "themed/",
            ".git/",
            "node_modules/",
            "*.lock",
            "*.bak*",
            "/usr/share/omarchy/default/agents/skills/*",
        ],
        volatile_files: &[],
    },
    HarnessSpec {
        id: "bak",
        roots: BAK_ROOTS,
        env_overrides: &["XDG_CONFIG_HOME"],
        authored_includes: &["config.toml"],
        hard_skips: &["identity*", "*.agekey", "*.lock", "blobs/"],
        volatile_files: &[],
    },
];

/// Looks up a built-in harness specification by its canonical lowercase ID.
#[must_use]
pub fn find_harness(id: &str) -> Option<&'static HarnessSpec> {
    HARNESS_SPECS.iter().find(|spec| spec.id == id)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn harness_specs_should_include_all_verified_harnesses_with_unique_ids() {
        let expected = [
            "antigravity",
            "gemini",
            "claude",
            "codex",
            "opencode",
            "agents",
            "pi",
            "cursor",
            "windsurf",
            "kilocode",
            "cline",
            "roocode",
            "kiro",
            "omarchy",
            "bak",
        ];
        let mut seen = HashSet::new();
        for spec in HARNESS_SPECS {
            assert!(seen.insert(spec.id), "duplicate harness id: {}", spec.id);
        }
        assert_eq!(seen.len(), expected.len());
        for id in expected {
            assert!(find_harness(id).is_some(), "missing harness: {id}");
        }
    }

    #[test]
    fn codex_and_opencode_should_use_plural_agents_dir() {
        let codex = find_harness("codex").unwrap();
        let opencode = find_harness("opencode").unwrap();
        assert!(codex.authored_includes.contains(&"agents/"));
        assert!(!codex.authored_includes.contains(&"agent/"));
        assert!(opencode.authored_includes.contains(&"agents/"));
        assert!(!opencode.authored_includes.contains(&"agent/"));
    }

    #[test]
    fn opencode_kilocode_and_bak_should_match_verified_os_roots() {
        let opencode = find_harness("opencode").unwrap();
        let linux_oc = opencode.roots_for(OsPlatform::Linux).next().unwrap();
        assert_eq!(linux_oc.kind, RootKind::Config);
        assert_eq!(linux_oc.rel_path, "opencode");
        let mac_oc = opencode.roots_for(OsPlatform::MacOs).next().unwrap();
        assert_eq!(mac_oc.kind, RootKind::Home);
        assert_eq!(mac_oc.rel_path, ".config/opencode");
        let win_oc = opencode.roots_for(OsPlatform::Windows).next().unwrap();
        assert_eq!(win_oc.kind, RootKind::Home);
        assert_eq!(win_oc.rel_path, ".config/opencode");
        assert!(opencode.authored_includes.contains(&"bun.lock"));
        assert!(opencode.hard_skips.contains(&"opencode.db"));

        let kilo = find_harness("kilocode").unwrap();
        let win_kilo = kilo.roots_for(OsPlatform::Windows).next().unwrap();
        assert_eq!(win_kilo.kind, RootKind::Config);
        assert_eq!(win_kilo.rel_path, "kilo");
        for platform in [OsPlatform::Linux, OsPlatform::MacOs, OsPlatform::Windows] {
            assert!(
                kilo.roots_for(platform)
                    .any(|r| r.kind == RootKind::Home && r.rel_path == ".kilo"),
                "kilocode must include ~/.kilo on {platform:?}"
            );
        }
        assert!(kilo.authored_includes.contains(&"rules/"));

        let bak = find_harness("bak").unwrap();
        let linux_bak = bak.roots_for(OsPlatform::Linux).next().unwrap();
        assert_eq!(linux_bak.kind, RootKind::Config);
        assert_eq!(linux_bak.rel_path, "bak/v2");

        let agents = find_harness("agents").unwrap();
        assert!(agents.authored_includes.contains(&"skills/"));
        assert!(agents.authored_includes.contains(&".skill-lock.json"));
        assert!(!agents.authored_includes.contains(&"manifest.json"));
    }

    #[test]
    fn phase1_cross_os_guards_should_hold_for_antigravity_codex_and_cursor() {
        let ag = find_harness("antigravity").unwrap();
        for platform in [OsPlatform::MacOs, OsPlatform::Windows] {
            assert!(
                ag.roots_for(platform).all(|r| r.kind != RootKind::Config),
                "antigravity must not guess undocumented {platform:?} config secrets roots"
            );
        }
        assert!(
            ag.roots_for(OsPlatform::Linux)
                .any(|r| r.kind == RootKind::Config && r.rel_path == "antigravity")
        );

        let codex = find_harness("codex").unwrap();
        assert!(codex.authored_includes.contains(&"skills/"));
        assert!(codex.authored_includes.contains(&"prompts/"));

        let cursor = find_harness("cursor").unwrap();
        assert!(
            cursor
                .hard_skips
                .contains(&"/usr/share/omarchy/default/agents/skills/*")
        );
    }

    #[test]
    fn gemini_should_skip_antigravity_collision_dirs() {
        let gemini = find_harness("gemini").unwrap();
        for skipped in [
            "config/",
            "antigravity-cli/",
            "antigravity/",
            "antigravity-ide/",
        ] {
            assert!(
                gemini.hard_skips.contains(&skipped),
                "gemini must skip {skipped}"
            );
        }
    }
}
