//! Harness discovery, root-to-canonical path mapping, fast hook matching,
//! symlink health inspection, and pending restore confirmation token storage.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use bak_cas::{FlatCasStore, SnapshotInputEntry};
use bak_core::{
    AppConfig, CanonicalRelPath, CaseFoldKey, EntryKind, FsError, HARNESS_SPECS, HarnessSpec,
    OsPlatform, SafeFs, SkipDecision, VerifiedRoot, is_omarchy_stock_symlink, should_skip_snapshot,
    validate_relative_symlink_target,
};
use bak_os::{EnvPaths, OsFs, walk_authored};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::app::AppContext;
use crate::wire::{BrokenSymlinkWire, CliError, ErrorCode};

const PENDING_TOKENS_REL: &str = "state/pending_tokens.json";
const MAX_PENDING_TOKENS: usize = 32;
const CLAUDE_STATE_FILE: &str = ".claude.json";

/// Mapping between one harness root on disk and its canonical relative prefix.
#[derive(Debug, Clone)]
pub(crate) struct MappedRoot {
    /// Owning harness identifier (e.g. `"claude"`, `"opencode"`).
    pub(crate) agent: &'static str,
    /// Verified host directory root (not dereferenced).
    pub(crate) fs_root: PathBuf,
    /// Canonical `/`-separated prefix beneath the logical user root (empty when `fs_root == home_dir`).
    pub(crate) canonical_prefix: String,
    /// Harness specification governing authored includes and hard skips.
    pub(crate) spec: &'static HarnessSpec,
    /// Prefix relative to `fs_root` (used when `fs_root` is shared like `home_dir`).
    pub(crate) rel_base: String,
}

/// Resolved live filesystem target backing a [`CanonicalRelPath`].
#[derive(Debug, Clone)]
pub(crate) struct ResolvedLiveLocation {
    /// Physical base directory passed to [`OsFs::verify_root`].
    pub(crate) base_dir: PathBuf,
    /// Canonical relative path beneath `base_dir`.
    pub(crate) rel_path: CanonicalRelPath,
}

/// Collected live snapshot entry paired with raw metadata.
#[derive(Debug, Clone)]
pub(crate) struct CollectedEntry {
    /// Canonical logical relative path (used inside CAS manifests and diffs).
    pub(crate) canonical_path: CanonicalRelPath,
    /// Entry kind (`Regular` or `Symlink`).
    pub(crate) kind: EntryKind,
    /// POSIX mode bits (or synthesized equivalent on Windows).
    pub(crate) mode: u32,
    /// Last modification time in Unix seconds.
    pub(crate) mtime_unix: i64,
    /// Raw file bytes for regular files (`None` for symlinks).
    pub(crate) bytes: Option<Vec<u8>>,
}

impl CollectedEntry {
    /// Converts into a [`SnapshotInputEntry`] for `bak-cas`.
    #[must_use]
    pub(crate) fn into_snapshot_input(self) -> SnapshotInputEntry {
        SnapshotInputEntry {
            path: self.canonical_path,
            kind: self.kind,
            mode: self.mode,
            mtime_unix: self.mtime_unix,
            bytes: self.bytes,
        }
    }
}

/// Collection summary returned by [`collect_authored_entries`].
#[derive(Debug, Default)]
pub(crate) struct CollectionResult {
    /// Collected authored entries ready for snapshot or diff.
    pub(crate) entries: Vec<CollectedEntry>,
    /// Count of Tier-0/Tier-1 entries skipped before reading bytes.
    pub(crate) skipped_policy: usize,
    /// Count of stock Omarchy symlinks skipped.
    pub(crate) skipped_omarchy_symlinks: usize,
}

/// Symlink health report used by `bak doctor`.
#[derive(Debug, Default)]
pub(crate) struct SymlinkScanReport {
    /// Count of skipped `/usr/share/omarchy/default/agents/skills/*` symlinks.
    pub(crate) omarchy_skipped_count: u64,
    /// Whether an Omarchy root or stock symlink was detected.
    pub(crate) omarchy_detected: bool,
    /// Dangling symlinks discovered without dereferencing link targets.
    pub(crate) broken_symlinks: Vec<BrokenSymlinkWire>,
}

/// Persisted metadata record for a pending two-phase restore/import preview token.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PendingTokenRecord {
    /// Opaque `ctok_<16 hex>` confirmation token.
    pub(crate) token: String,
    /// Operation kind (`"restore"`, `"undo"`, or `"import"`).
    pub(crate) kind: String,
    /// Target snapshot identifier (from CAS manifest or bundle header).
    pub(crate) snapshot_id: String,
    /// Optional sorted path subset filter (empty means full snapshot).
    pub(crate) paths: Vec<String>,
    /// Lowercase hex SHA-256 live fingerprint captured during preview.
    pub(crate) live_fingerprint_hex: String,
    /// Optional lowercase hex SHA-256 fingerprint of bundle contents (for `import`).
    pub(crate) bundle_fingerprint_hex: Option<String>,
    /// Unix timestamp when this token was minted.
    pub(crate) created_at_unix: i64,
    /// Unix timestamp when this token expires.
    pub(crate) expires_at_unix: i64,
}

/// Builds all mapped harness roots for the active [`EnvPaths`].
#[must_use]
pub(crate) fn mapped_roots(paths: &EnvPaths) -> Vec<MappedRoot> {
    let mut out = Vec::new();
    for spec in HARNESS_SPECS {
        for resolved in paths.resolve_harness_roots_from_process(spec) {
            let (fs_root, canonical_prefix, rel_base) = classify_root(paths, spec, &resolved);
            out.push(MappedRoot {
                agent: spec.id,
                fs_root,
                canonical_prefix,
                spec,
                rel_base,
            });
        }
    }
    out
}

fn classify_root(
    paths: &EnvPaths,
    spec: &HarnessSpec,
    resolved: &Path,
) -> (PathBuf, String, String) {
    if let Ok(stripped) = resolved.strip_prefix(&paths.home_dir) {
        let rel = path_to_posix(stripped);
        return (paths.home_dir.clone(), rel.clone(), rel);
    }
    if let Ok(stripped) = resolved.strip_prefix(&paths.config_root) {
        let rel = path_to_posix(stripped);
        let canonical = if rel.is_empty() {
            ".config".to_owned()
        } else {
            format!(".config/{rel}")
        };
        return (paths.config_root.clone(), canonical, rel);
    }
    if let Ok(stripped) = resolved.strip_prefix(&paths.data_root) {
        let rel = path_to_posix(stripped);
        let canonical = if rel.is_empty() {
            ".local/share".to_owned()
        } else {
            format!(".local/share/{rel}")
        };
        return (paths.data_root.clone(), canonical, rel);
    }
    let fallback = spec
        .roots_for(paths.platform)
        .next()
        .map_or_else(|| spec.id.to_owned(), |r| r.rel_path.to_owned());
    let canonical = if paths.platform == OsPlatform::Linux && spec.id == "opencode" {
        ".config/opencode".to_owned()
    } else {
        fallback
    };
    (resolved.to_path_buf(), canonical, String::new())
}

/// Resolves the canonical owner agent identifier for a canonical logical relative path.
#[must_use]
pub(crate) fn agent_for_path(canonical_path: &CanonicalRelPath) -> Option<&'static str> {
    let folded = canonical_path.case_fold_key();
    let s = folded.as_str();
    if s == CLAUDE_STATE_FILE {
        return Some("claude");
    }
    let candidates: &[(&str, &str)] = &[
        (".gemini/antigravity-cli/", "antigravity"),
        (".gemini/config/", "antigravity"),
        (".config/antigravity/", "antigravity"),
        (".gemini/", "gemini"),
        (".claude/", "claude"),
        (".codex/", "codex"),
        (".config/opencode/", "opencode"),
        ("opencode/", "opencode"),
        (".agents/", "agents"),
        (".pi/agent/", "pi"),
        (".cursor/", "cursor"),
        (".codeium/windsurf/", "windsurf"),
        (".config/kilo/", "kilocode"),
        ("kilo/", "kilocode"),
        (".kiro/", "kiro"),
        (".config/omarchy/", "omarchy"),
        (".config/bak/v2/", "bak"),
        ("bak/v2/", "bak"),
    ];
    for &(prefix, agent) in candidates {
        if s.starts_with(prefix) {
            return Some(agent);
        }
    }
    if s.contains("kilocode.kilo-code/") {
        return Some("kilocode");
    }
    if s.contains("saoudrizwan.claude-dev/") {
        return Some("cline");
    }
    if s.contains("rooveterinaryinc.roo-cline/") {
        return Some("roocode");
    }
    None
}

/// Resolves a canonical relative path back to its physical `(base_dir, rel_path)` root.
#[must_use]
pub(crate) fn resolve_live_location(
    paths: &EnvPaths,
    canonical_path: &CanonicalRelPath,
) -> Option<ResolvedLiveLocation> {
    if canonical_path.case_fold_key().as_str() == CLAUDE_STATE_FILE {
        return Some(ResolvedLiveLocation {
            base_dir: paths.home_dir.clone(),
            rel_path: canonical_path.clone(),
        });
    }

    let key = canonical_path.case_fold_key();
    let mut best: Option<(usize, MappedRoot)> = None;
    for root in mapped_roots(paths) {
        let prefix = root.canonical_prefix.to_lowercase();
        let prefix_with_slash = format!("{prefix}/");
        if key.as_str().starts_with(&prefix_with_slash) {
            let score = prefix.len();
            if best.as_ref().is_none_or(|(best_len, _)| score > *best_len) {
                best = Some((score, root));
            }
        }
    }

    if let Some((_, root)) = best {
        let suffix =
            strip_prefix_case_insensitive(canonical_path.as_str(), &root.canonical_prefix)?;
        let physical_rel_str = if root.rel_base.is_empty() {
            suffix.to_owned()
        } else {
            format!("{}/{}", root.rel_base, suffix)
        };
        let rel_path = CanonicalRelPath::parse(&physical_rel_str).ok()?;
        return Some(ResolvedLiveLocation {
            base_dir: root.fs_root,
            rel_path,
        });
    }

    Some(ResolvedLiveLocation {
        base_dir: paths.home_dir.clone(),
        rel_path: canonical_path.clone(),
    })
}

/// Collects authored entries across all detected harnesses (or a single `filter_agent`).
///
/// Never follows symlinks, skips Omarchy stock symlinks, skips Tier-0 unconditionally,
/// skips Tier-1 when `config.include_credentials` is `false`, and explicitly includes
/// `~/.claude.json` so volatile `900s` debounce works identically.
///
/// # Errors
///
/// Returns [`CliError`] if root verification or reading an authored entry fails.
pub(crate) fn collect_authored_entries(
    ctx: &AppContext,
    config: &AppConfig,
    filter_agent: Option<&str>,
) -> Result<CollectionResult, CliError> {
    let roots = mapped_roots(&ctx.paths);
    let mut entries = Vec::new();
    let mut seen_keys = HashSet::<CaseFoldKey>::new();
    let mut skipped_policy = 0usize;
    let mut skipped_omarchy_symlinks = 0usize;

    for root in roots {
        if filter_agent.is_some_and(|want| want != root.agent) {
            continue;
        }
        let harness_dir = if root.rel_base.is_empty() {
            root.fs_root.clone()
        } else {
            join_rel(&root.fs_root, &root.rel_base)
        };
        if !harness_dir.exists() {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&harness_dir) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }

        let authored = walk_authored(
            &harness_dir,
            root.spec.authored_includes,
            root.spec.hard_skips,
        )
        .map_err(CliError::from)?;
        if !authored.is_empty() {
            let verified_harness_root = OsFs::verify_root(&harness_dir)?;

            for item in authored {
                let canonical_str = if root.canonical_prefix.is_empty() {
                    item.rel_path.as_str().to_owned()
                } else {
                    format!("{}/{}", root.canonical_prefix, item.rel_path.as_str())
                };
                let canonical_path = CanonicalRelPath::parse(&canonical_str)
                    .map_err(|err| CliError::validation(format!("collect entry path: {err}")))?;

                let fold_key = canonical_path.case_fold_key();
                if seen_keys.contains(&fold_key) {
                    continue;
                }
                if let EntryKind::Symlink { ref target } = item.kind
                    && is_omarchy_stock_symlink(target)
                {
                    skipped_omarchy_symlinks += 1;
                    continue;
                }
                match should_skip_snapshot(&canonical_path, config.include_credentials) {
                    SkipDecision::SkipAlwaysExcluded { .. }
                    | SkipDecision::SkipCredential { .. } => {
                        skipped_policy += 1;
                        seen_keys.insert(fold_key);
                        continue;
                    }
                    SkipDecision::Include => {}
                }

                let meta = ctx.fs.metadata(&verified_harness_root, &item.rel_path)?;
                let bytes = match item.kind {
                    EntryKind::Regular => {
                        let raw = ctx.fs.read_file(&verified_harness_root, &item.rel_path)?;
                        Some(raw)
                    }
                    EntryKind::Symlink { .. } => None,
                };

                seen_keys.insert(fold_key);
                entries.push(CollectedEntry {
                    canonical_path,
                    kind: item.kind,
                    mode: meta.mode,
                    mtime_unix: meta.mtime_unix,
                    bytes,
                });
            }
        }

        if config.include_credentials {
            collect_opt_in_credentials(ctx, &root, &harness_dir, &mut seen_keys, &mut entries)?;
        }
    }

    if filter_agent.is_none_or(|want| want == "claude") {
        collect_claude_state_file(ctx, config, &mut seen_keys, &mut entries)?;
    }

    entries.sort_by_key(|entry| entry.canonical_path.case_fold_key());
    Ok(CollectionResult {
        entries,
        skipped_policy,
        skipped_omarchy_symlinks,
    })
}

fn collect_opt_in_credentials(
    ctx: &AppContext,
    root: &MappedRoot,
    harness_dir: &Path,
    seen_keys: &mut HashSet<CaseFoldKey>,
    entries: &mut Vec<CollectedEntry>,
) -> Result<(), CliError> {
    let rel_candidates: &[&str] = match root.agent {
        "claude" => &[".credentials.json", "settings_cache.json"],
        "codex" => &["auth.json", "settings_cache.json"],
        "gemini" => &[
            "oauth_creds.json",
            "google_accounts.json",
            "settings_cache.json",
        ],
        "opencode" => &["auth.json", "mcp-auth.json", "account.json"],
        "antigravity" => &[
            "mcp_oauth_tokens.json",
            "plugin-secrets.json",
            "credential-user-scope",
        ],
        "pi" => &["auth.json", "mcp-auth.json"],
        _ => &[],
    };
    if rel_candidates.is_empty() {
        return Ok(());
    }
    let verified_harness_root = OsFs::verify_root(harness_dir)?;
    for &rel_str in rel_candidates {
        let local_rel = CanonicalRelPath::parse(rel_str)
            .map_err(|err| CliError::validation(format!("credential path: {err}")))?;
        let canonical_str = if root.canonical_prefix.is_empty() {
            rel_str.to_owned()
        } else {
            format!("{}/{rel_str}", root.canonical_prefix)
        };
        let canonical_path = CanonicalRelPath::parse(&canonical_str)
            .map_err(|err| CliError::validation(format!("credential canonical path: {err}")))?;
        let fold_key = canonical_path.case_fold_key();
        if seen_keys.contains(&fold_key) {
            continue;
        }
        if !matches!(
            should_skip_snapshot(&canonical_path, true),
            SkipDecision::Include
        ) {
            continue;
        }
        let meta = match ctx.fs.metadata(&verified_harness_root, &local_rel) {
            Ok(m) => m,
            Err(FsError::NotFound) => continue,
            Err(err) => return Err(CliError::from(err)),
        };
        if meta.kind != EntryKind::Regular {
            continue;
        }
        let raw = ctx.fs.read_file(&verified_harness_root, &local_rel)?;
        seen_keys.insert(fold_key);
        entries.push(CollectedEntry {
            canonical_path,
            kind: EntryKind::Regular,
            mode: meta.mode,
            mtime_unix: meta.mtime_unix,
            bytes: Some(raw),
        });
    }
    Ok(())
}

fn collect_claude_state_file(
    ctx: &AppContext,
    config: &AppConfig,
    seen_keys: &mut HashSet<CaseFoldKey>,
    entries: &mut Vec<CollectedEntry>,
) -> Result<(), CliError> {
    let claude_json = ctx.paths.home_dir.join(CLAUDE_STATE_FILE);
    if !claude_json.exists() {
        return Ok(());
    }
    let Ok(meta) = std::fs::symlink_metadata(&claude_json) else {
        return Ok(());
    };
    if !meta.file_type().is_file() {
        return Ok(());
    }
    let canonical_path = CanonicalRelPath::parse(CLAUDE_STATE_FILE)
        .map_err(|err| CliError::validation(format!("claude state file path: {err}")))?;
    let fold_key = canonical_path.case_fold_key();
    if seen_keys.contains(&fold_key) {
        return Ok(());
    }
    if !matches!(
        should_skip_snapshot(&canonical_path, config.include_credentials),
        SkipDecision::Include
    ) {
        return Ok(());
    }

    let home_root = OsFs::verify_root(&ctx.paths.home_dir)?;
    let entry_meta = ctx.fs.metadata(&home_root, &canonical_path)?;
    let raw = ctx.fs.read_file(&home_root, &canonical_path)?;
    seen_keys.insert(fold_key);
    entries.push(CollectedEntry {
        canonical_path,
        kind: EntryKind::Regular,
        mode: entry_meta.mode,
        mtime_unix: entry_meta.mtime_unix,
        bytes: Some(raw),
    });
    Ok(())
}

/// Lists detected harness IDs without reading file contents (fast, read-only).
#[must_use]
pub(crate) fn detect_tracked_agents(paths: &EnvPaths) -> Vec<String> {
    let mut set = BTreeSet::new();
    for root in mapped_roots(paths) {
        let dir = if root.rel_base.is_empty() {
            root.fs_root
        } else {
            join_rel(&root.fs_root, &root.rel_base)
        };
        if dir.is_dir() {
            set.insert(root.agent.to_owned());
        }
    }
    if paths.home_dir.join(CLAUDE_STATE_FILE).is_file() {
        set.insert("claude".to_owned());
    }
    set.into_iter().collect()
}

/// Fast pure-memory check answering whether `raw_path` points inside a watched harness config.
///
/// Zero lock acquisition, zero CAS I/O, zero TOML loading. Returns the matched agent ID.
#[must_use]
pub(crate) fn match_watched_hook_path(paths: &EnvPaths, raw_path: &str) -> Option<&'static str> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.replace('\\', "/");
    let folded = if paths.platform == OsPlatform::Windows {
        normalized.to_lowercase()
    } else {
        normalized
    };

    let home_norm = path_to_posix(&paths.home_dir);
    let claude_json = format!("{home_norm}/{CLAUDE_STATE_FILE}");
    let claude_json_cmp = if paths.platform == OsPlatform::Windows {
        claude_json.to_lowercase()
    } else {
        claude_json
    };
    if folded == claude_json_cmp || folded == CLAUDE_STATE_FILE || folded == "~/.claude.json" {
        return Some("claude");
    }

    for root in mapped_roots(paths) {
        let dir = if root.rel_base.is_empty() {
            root.fs_root
        } else {
            join_rel(&root.fs_root, &root.rel_base)
        };
        let dir_norm = path_to_posix(&dir);
        let dir_cmp = if paths.platform == OsPlatform::Windows {
            dir_norm.to_lowercase()
        } else {
            dir_norm
        };
        let prefix = format!("{dir_cmp}/");
        if folded == dir_cmp || folded.starts_with(&prefix) {
            return Some(root.agent);
        }
        let tilde_prefix = format!("~/{}/", root.canonical_prefix);
        let tilde_cmp = if paths.platform == OsPlatform::Windows {
            tilde_prefix.to_lowercase()
        } else {
            tilde_prefix
        };
        if folded.starts_with(&tilde_cmp) {
            return Some(root.agent);
        }
        let rel_prefix = format!("{}/", root.canonical_prefix);
        let rel_cmp = if paths.platform == OsPlatform::Windows {
            rel_prefix.to_lowercase()
        } else {
            rel_prefix
        };
        if folded.starts_with(&rel_cmp) {
            return Some(root.agent);
        }
    }

    None
}

/// Scans harness authored roots for Omarchy stock symlinks and dangling symlinks
/// without dereferencing symlink chains.
#[must_use]
pub(crate) fn scan_symlinks_readonly(paths: &EnvPaths) -> SymlinkScanReport {
    let mut report = SymlinkScanReport::default();
    let mut seen_broken = BTreeSet::new();

    for root in mapped_roots(paths) {
        let harness_dir = if root.rel_base.is_empty() {
            root.fs_root.clone()
        } else {
            join_rel(&root.fs_root, &root.rel_base)
        };
        if root.agent == "omarchy" && harness_dir.exists() {
            report.omarchy_detected = true;
        }
        if !harness_dir.is_dir() {
            continue;
        }
        scan_dir_for_symlinks(
            &harness_dir,
            &harness_dir,
            root.agent,
            &root.canonical_prefix,
            &mut report,
            &mut seen_broken,
            0,
        );
    }

    report
}

fn scan_dir_for_symlinks(
    harness_root: &Path,
    dir: &Path,
    agent: &'static str,
    canonical_prefix: &str,
    report: &mut SymlinkScanReport,
    seen_broken: &mut BTreeSet<String>,
    depth: usize,
) {
    if depth > 6 {
        return;
    }
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let ftype = meta.file_type();
        if ftype.is_symlink() {
            let Ok(target_path) = std::fs::read_link(&path) else {
                continue;
            };
            let target = target_path.to_string_lossy();
            if is_omarchy_stock_symlink(&target) {
                report.omarchy_detected = true;
                report.omarchy_skipped_count = report.omarchy_skipped_count.saturating_add(1);
                continue;
            }
            let target_exists = if target_path.is_absolute() {
                std::fs::symlink_metadata(&target_path).is_ok()
            } else {
                dir.join(&target_path)
                    .components()
                    .as_path()
                    .symlink_metadata()
                    .is_ok()
            };
            if !target_exists {
                let rel = path
                    .strip_prefix(harness_root)
                    .map_or_else(|_| String::new(), path_to_posix);
                let canonical = if canonical_prefix.is_empty() {
                    rel
                } else {
                    format!("{canonical_prefix}/{rel}")
                };
                if !canonical.is_empty() && seen_broken.insert(canonical.clone()) {
                    report.broken_symlinks.push(BrokenSymlinkWire {
                        path: canonical,
                        agent: Some(agent.to_owned()),
                        reason: "symlink target does not exist".to_owned(),
                    });
                }
            }
        } else if ftype.is_dir() {
            let name = entry.file_name();
            if matches!(
                name.to_str(),
                Some(".git" | "node_modules" | "cache" | "sessions" | "brain" | "conversations")
            ) {
                continue;
            }
            scan_dir_for_symlinks(
                harness_root,
                &path,
                agent,
                canonical_prefix,
                report,
                seen_broken,
                depth + 1,
            );
        }
    }
}

/// Live entry state read safely through [`OsFs`].
pub(crate) enum LiveState {
    /// Target file or symlink does not exist.
    Absent,
    /// Regular file with zeroized raw bytes.
    Regular {
        /// Exact raw file bytes.
        bytes: Zeroizing<Vec<u8>>,
        /// POSIX mode bits.
        mode: u32,
        /// Last modification time in Unix seconds.
        mtime_unix: i64,
    },
    /// Symbolic link storing its raw target string.
    Symlink {
        /// Raw symlink target string.
        target: String,
        /// POSIX mode bits.
        mode: u32,
        /// Last modification time in Unix seconds.
        mtime_unix: i64,
    },
}

/// Reads a single live entry via [`OsFs`] without dereferencing symlinks.
///
/// # Errors
///
/// Returns [`CliError`] if root verification or safe reading fails.
pub(crate) fn read_live_state(
    ctx: &AppContext,
    canonical_path: &CanonicalRelPath,
) -> Result<LiveState, CliError> {
    let Some(loc) = resolve_live_location(&ctx.paths, canonical_path) else {
        return Ok(LiveState::Absent);
    };
    if !loc.base_dir.exists() {
        return Ok(LiveState::Absent);
    }
    let root = OsFs::verify_root(&loc.base_dir)?;
    let meta = match ctx.fs.metadata(&root, &loc.rel_path) {
        Ok(m) => m,
        Err(FsError::NotFound) => return Ok(LiveState::Absent),
        Err(err) => return Err(CliError::from(err)),
    };
    match meta.kind {
        EntryKind::Regular => {
            let bytes = Zeroizing::new(ctx.fs.read_file(&root, &loc.rel_path)?);
            Ok(LiveState::Regular {
                bytes,
                mode: meta.mode,
                mtime_unix: meta.mtime_unix,
            })
        }
        EntryKind::Symlink { .. } => {
            let target = ctx.fs.read_link(&root, &loc.rel_path)?;
            Ok(LiveState::Symlink {
                target,
                mode: meta.mode,
                mtime_unix: meta.mtime_unix,
            })
        }
    }
}

/// Writes or removes a single live entry atomically via [`OsFs`].
///
/// # Errors
///
/// Returns [`CliError`] if root verification, directory creation, or atomic write fails.
pub(crate) fn write_live_regular(
    ctx: &AppContext,
    canonical_path: &CanonicalRelPath,
    bytes: &[u8],
    mode: u32,
) -> Result<(), CliError> {
    let loc = resolve_live_location(&ctx.paths, canonical_path)
        .ok_or_else(|| CliError::validation("resolve live target path failed"))?;
    std::fs::create_dir_all(&loc.base_dir).map_err(|err| {
        CliError::new(
            ErrorCode::IoError,
            format!("restore create base directory failed ({:?})", err.kind()),
            false,
            None,
        )
    })?;
    let root: VerifiedRoot = OsFs::verify_root(&loc.base_dir)?;
    if let Some(parent) = loc.rel_path.parent() {
        let parent_rel = CanonicalRelPath::parse(parent)
            .map_err(|err| CliError::validation(format!("restore parent path: {err}")))?;
        ctx.fs.ensure_private_dir(&root, Some(&parent_rel))?;
    }
    ctx.fs.write_atomic(&root, &loc.rel_path, bytes, mode)?;
    Ok(())
}

/// Recreates a relative symlink at `canonical_path` via [`OsFs`].
///
/// # Errors
///
/// Returns [`CliError`] if symlink creation is unsupported or fails.
pub(crate) fn write_live_symlink(
    ctx: &AppContext,
    canonical_path: &CanonicalRelPath,
    target: &str,
) -> Result<(), CliError> {
    let loc = resolve_live_location(&ctx.paths, canonical_path)
        .ok_or_else(|| CliError::validation("resolve live symlink target path failed"))?;
    // Validate strictly before creating directories or removing the existing live entry.
    validate_relative_symlink_target(&loc.rel_path, target)
        .map_err(|_| CliError::from(FsError::SymlinkRefused))?;
    std::fs::create_dir_all(&loc.base_dir).map_err(|err| {
        CliError::new(
            ErrorCode::IoError,
            format!("restore create base directory failed ({:?})", err.kind()),
            false,
            None,
        )
    })?;
    let root = OsFs::verify_root(&loc.base_dir)?;
    if let Some(parent) = loc.rel_path.parent() {
        let parent_rel = CanonicalRelPath::parse(parent)
            .map_err(|err| CliError::validation(format!("restore parent path: {err}")))?;
        ctx.fs.ensure_private_dir(&root, Some(&parent_rel))?;
    }
    match ctx.fs.remove_file(&root, &loc.rel_path) {
        Ok(()) | Err(FsError::NotFound) => {}
        Err(err) => return Err(CliError::from(err)),
    }
    ctx.fs
        .create_symlink_relative(&root, &loc.rel_path, target)?;
    Ok(())
}

/// Removes a live entry at `canonical_path` via [`OsFs`], ignoring missing entries.
///
/// # Errors
///
/// Returns [`CliError`] if root verification or safe removal fails.
pub(crate) fn remove_live_entry(
    ctx: &AppContext,
    canonical_path: &CanonicalRelPath,
) -> Result<(), CliError> {
    let Some(loc) = resolve_live_location(&ctx.paths, canonical_path) else {
        return Ok(());
    };
    if !loc.base_dir.exists() {
        return Ok(());
    }
    let root = OsFs::verify_root(&loc.base_dir)?;
    match ctx.fs.remove_file(&root, &loc.rel_path) {
        Ok(()) | Err(FsError::NotFound) => Ok(()),
        Err(err) => Err(CliError::from(err)),
    }
}

/// Persists a preview confirmation token record (metadata only, zero secrets) inside `store/state/`.
///
/// # Errors
///
/// Returns [`CliError`] if writing or serializing the token store fails.
pub(crate) fn save_pending_token(
    store: &FlatCasStore,
    fs: OsFs,
    record: PendingTokenRecord,
    now_unix: i64,
) -> Result<(), CliError> {
    let mut records = load_pending_tokens(store, fs)?;
    records.retain(|r| r.expires_at_unix > now_unix && r.token != record.token);
    records.push(record);
    if records.len() > MAX_PENDING_TOKENS {
        let drop_count = records.len() - MAX_PENDING_TOKENS;
        records.drain(0..drop_count);
    }
    write_pending_tokens(store, fs, &records)
}

/// Looks up a pending confirmation token record without deleting it.
///
/// # Errors
///
/// Returns [`CliError`] if reading or parsing the token store fails.
pub(crate) fn find_pending_token(
    store: &FlatCasStore,
    fs: OsFs,
    token: &str,
) -> Result<Option<PendingTokenRecord>, CliError> {
    let records = load_pending_tokens(store, fs)?;
    Ok(records
        .into_iter()
        .find(|r| constant_time_eq(&r.token, token)))
}

/// Removes a consumed confirmation token record from `store/state/pending_tokens.json`.
///
/// # Errors
///
/// Returns [`CliError`] if updating the token store fails.
pub(crate) fn consume_pending_token(
    store: &FlatCasStore,
    fs: OsFs,
    token: &str,
    now_unix: i64,
) -> Result<(), CliError> {
    let mut records = load_pending_tokens(store, fs)?;
    records.retain(|r| r.expires_at_unix > now_unix && !constant_time_eq(&r.token, token));
    write_pending_tokens(store, fs, &records)
}

fn load_pending_tokens(
    store: &FlatCasStore,
    fs: OsFs,
) -> Result<Vec<PendingTokenRecord>, CliError> {
    let rel = CanonicalRelPath::parse(PENDING_TOKENS_REL)
        .map_err(|err| CliError::validation(format!("pending tokens path: {err}")))?;
    let bytes = match fs.read_file(store.root(), &rel) {
        Ok(b) => b,
        Err(FsError::NotFound) => return Ok(Vec::new()),
        Err(err) => return Err(CliError::from(err)),
    };
    serde_json::from_slice(&bytes).map_err(|_| {
        CliError::new(
            ErrorCode::CasCorrupt,
            "parse pending restore tokens: invalid json",
            false,
            None,
        )
    })
}

fn write_pending_tokens(
    store: &FlatCasStore,
    fs: OsFs,
    records: &[PendingTokenRecord],
) -> Result<(), CliError> {
    let state_rel = CanonicalRelPath::parse("state")
        .map_err(|err| CliError::validation(format!("pending tokens dir: {err}")))?;
    let rel = CanonicalRelPath::parse(PENDING_TOKENS_REL)
        .map_err(|err| CliError::validation(format!("pending tokens path: {err}")))?;
    let bytes = serde_json::to_vec_pretty(records).map_err(|_| {
        CliError::new(
            ErrorCode::IoError,
            "serialize pending restore tokens failed",
            false,
            None,
        )
    })?;
    fs.ensure_private_dir(store.root(), Some(&state_rel))?;
    fs.write_atomic(store.root(), &rel, &bytes, 0o600)?;
    Ok(())
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.bytes().zip(b.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn join_rel(base: &Path, rel: &str) -> PathBuf {
    let mut path = base.to_path_buf();
    for seg in rel.split('/') {
        if !seg.is_empty() {
            path.push(seg);
        }
    }
    path
}

fn path_to_posix(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_owned()
}

fn strip_prefix_case_insensitive<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let val_lower = value.to_lowercase();
    let pref_lower = prefix.to_lowercase();
    if val_lower.starts_with(&pref_lower) {
        let rest = value.get(prefix.len()..)?;
        rest.strip_prefix('/')
    } else {
        None
    }
}
