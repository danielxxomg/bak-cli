//! Cross-OS path resolution (`bak/v2/` namespace) and symlink-safe authored walking.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use bak_core::agents::{HarnessSpec, OsPlatform, RootKind};
use bak_core::error::FsError;
use bak_core::policy::is_omarchy_stock_symlink;
use bak_core::types::{CanonicalRelPath, EntryKind};
use etcetera::BaseStrategy;
use globset::{Glob, GlobSet, GlobSetBuilder};
use walkdir::WalkDir;

/// Resolved directory layout for `bak` v2 plus a read-only legacy v1 hint.
///
/// The v1 hint is surfaced solely for `bak doctor`; v2 code never creates,
/// writes, or migrates files under `<config_root>/bak/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvPaths {
    /// Target operating system layout.
    pub platform: OsPlatform,
    /// User home directory (`HOME` / `%USERPROFILE%`).
    pub home_dir: PathBuf,
    /// OS configuration base directory.
    pub config_root: PathBuf,
    /// OS data base directory.
    pub data_root: PathBuf,
    /// OS state base directory (falls back to `data_root` on platforms without one).
    pub state_root: PathBuf,
    /// `<config_root>/bak/v2/config.toml`.
    pub config_file: PathBuf,
    /// `<data_root>/bak/v2/store`.
    pub store_dir: PathBuf,
    /// `<state_root>/bak/v2`.
    pub state_dir: PathBuf,
    /// Read-only legacy hint: `<config_root>/bak/config.json`.
    pub v1_legacy_config_hint: PathBuf,
}

impl EnvPaths {
    /// Constructs [`EnvPaths`] from explicit root directories (pure, no env reads).
    #[must_use]
    pub fn from_roots(
        platform: OsPlatform,
        home_dir: PathBuf,
        config_root: PathBuf,
        data_root: PathBuf,
        state_root: Option<PathBuf>,
    ) -> Self {
        let resolved_state = state_root.unwrap_or_else(|| data_root.clone());
        let config_file = config_root.join("bak").join("v2").join("config.toml");
        let store_dir = data_root.join("bak").join("v2").join("store");
        let state_dir = resolved_state.join("bak").join("v2");
        let v1_legacy_config_hint = config_root.join("bak").join("config.json");
        Self {
            platform,
            home_dir,
            config_root,
            data_root,
            state_root: resolved_state,
            config_file,
            store_dir,
            state_dir,
            v1_legacy_config_hint,
        }
    }

    /// Resolves [`EnvPaths`] from the live process environment using `etcetera`.
    ///
    /// Linux uses XDG via [`etcetera::choose_base_strategy`]; macOS and Windows
    /// use [`etcetera::choose_native_strategy`].
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if the OS home directory cannot be determined.
    pub fn from_process() -> Result<Self, FsError> {
        #[cfg(target_os = "macos")]
        let (platform, strategy) = (
            OsPlatform::MacOs,
            etcetera::choose_native_strategy().map_err(|_| FsError::Io {
                context: "resolve env paths: home directory unavailable".to_owned(),
            })?,
        );
        #[cfg(target_os = "windows")]
        let (platform, strategy) = (
            OsPlatform::Windows,
            etcetera::choose_native_strategy().map_err(|_| FsError::Io {
                context: "resolve env paths: home directory unavailable".to_owned(),
            })?,
        );
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let (platform, strategy) = (
            OsPlatform::Linux,
            etcetera::choose_base_strategy().map_err(|_| FsError::Io {
                context: "resolve env paths: home directory unavailable".to_owned(),
            })?,
        );

        Ok(Self::from_roots(
            platform,
            strategy.home_dir().to_path_buf(),
            strategy.config_dir(),
            strategy.data_dir(),
            strategy.state_dir(),
        ))
    }

    /// Resolves [`EnvPaths`] purely from an explicit environment key/value slice.
    ///
    /// Useful for cross-OS unit tests and `TestEnv` without mutating process env.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if the required home variable (`HOME` or `USERPROFILE`)
    /// is missing or empty.
    pub fn from_env_map(platform: OsPlatform, vars: &[(String, String)]) -> Result<Self, FsError> {
        let lookup = |key: &str| lookup_env_slice(vars, key);
        match platform {
            OsPlatform::Linux => {
                let home = required_non_empty(lookup("HOME"), "HOME")?;
                let home_dir = PathBuf::from(home);
                let config_root = lookup("XDG_CONFIG_HOME")
                    .filter(|val| val.starts_with('/'))
                    .map_or_else(|| home_dir.join(".config"), PathBuf::from);
                let data_root = lookup("XDG_DATA_HOME")
                    .filter(|val| val.starts_with('/'))
                    .map_or_else(|| home_dir.join(".local/share"), PathBuf::from);
                let state_root = lookup("XDG_STATE_HOME")
                    .filter(|val| val.starts_with('/'))
                    .map_or_else(|| home_dir.join(".local/state"), PathBuf::from);
                Ok(Self::from_roots(
                    platform,
                    home_dir,
                    config_root,
                    data_root,
                    Some(state_root),
                ))
            }
            OsPlatform::MacOs => {
                let home = required_non_empty(lookup("HOME"), "HOME")?;
                let home_dir = PathBuf::from(home);
                // Matches `etcetera::base_strategy::Apple`.
                let config_root = home_dir.join("Library/Preferences");
                let data_root = home_dir.join("Library/Application Support");
                Ok(Self::from_roots(
                    platform,
                    home_dir,
                    config_root,
                    data_root,
                    None,
                ))
            }
            OsPlatform::Windows => {
                let home = required_non_empty(lookup("USERPROFILE"), "USERPROFILE")?;
                let home_dir = PathBuf::from(home);
                let config_root = lookup("APPDATA")
                    .filter(|val| !val.is_empty())
                    .map_or_else(|| home_dir.join("AppData/Roaming"), PathBuf::from);
                let data_root = lookup("LOCALAPPDATA")
                    .filter(|val| !val.is_empty())
                    .map_or_else(|| home_dir.join("AppData/Local"), PathBuf::from);
                Ok(Self::from_roots(
                    platform,
                    home_dir,
                    config_root,
                    data_root,
                    None,
                ))
            }
        }
    }

    /// Resolves all root directories for `spec` on `self.platform` using an
    /// injected environment lookup function (never touches `std::env` directly).
    #[must_use]
    pub fn resolve_harness_roots<F>(&self, spec: &HarnessSpec, env_lookup: F) -> Vec<PathBuf>
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut out = Vec::new();
        let mut seen = HashSet::new();

        let push_unique = |path: PathBuf, out: &mut Vec<PathBuf>, seen: &mut HashSet<String>| {
            let key = if self.platform == OsPlatform::Windows {
                path.to_string_lossy().replace('\\', "/").to_lowercase()
            } else {
                path.to_string_lossy().into_owned()
            };
            if seen.insert(key) {
                out.push(path);
            }
        };

        for root in spec.roots_for(self.platform) {
            let resolved = self.resolve_single_root(spec.id, root.kind, root.rel_path, &env_lookup);
            push_unique(resolved, &mut out, &mut seen);
        }

        out
    }

    /// Convenience wrapper resolving harness roots from an explicit slice of `(key, value)` pairs.
    #[must_use]
    pub fn resolve_harness_roots_with_slice(
        &self,
        spec: &HarnessSpec,
        vars: &[(String, String)],
    ) -> Vec<PathBuf> {
        self.resolve_harness_roots(spec, |key| lookup_env_slice(vars, key).map(str::to_owned))
    }

    /// Convenience wrapper resolving harness roots from the live process environment.
    #[must_use]
    pub fn resolve_harness_roots_from_process(&self, spec: &HarnessSpec) -> Vec<PathBuf> {
        self.resolve_harness_roots(spec, |key| std::env::var(key).ok())
    }

    fn resolve_single_root<F>(
        &self,
        harness_id: &str,
        kind: RootKind,
        rel_path: &str,
        env_lookup: &F,
    ) -> PathBuf
    where
        F: Fn(&str) -> Option<String>,
    {
        if let Some(overridden) = resolve_override(harness_id, rel_path, env_lookup) {
            return overridden;
        }
        let base = match kind {
            RootKind::Home => &self.home_dir,
            RootKind::Config => &self.config_root,
            RootKind::Data => &self.data_root,
            RootKind::VsCodeGlobalStorage => {
                let storage_base = if self.platform == OsPlatform::MacOs {
                    &self.data_root
                } else {
                    &self.config_root
                };
                return storage_base.join("Code/User/globalStorage").join(rel_path);
            }
        };
        join_rel_segments(base, rel_path)
    }
}

fn resolve_override<F>(harness_id: &str, rel_path: &str, env_lookup: &F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let non_empty = |key: &str| env_lookup(key).filter(|val| !val.trim().is_empty());
    match (harness_id, rel_path) {
        ("claude", ".claude") => non_empty("CLAUDE_CONFIG_DIR").map(PathBuf::from),
        ("codex", ".codex") => non_empty("CODEX_HOME").map(PathBuf::from),
        ("gemini", ".gemini") => {
            non_empty("GEMINI_CLI_HOME").map(|dir| PathBuf::from(dir).join(".gemini"))
        }
        ("antigravity", ".gemini/config") => {
            non_empty("ANTIGRAVITY_GEMINI_DIR").map(|dir| PathBuf::from(dir).join("config"))
        }
        ("antigravity", ".gemini/antigravity-cli") => {
            non_empty("ANTIGRAVITY_APP_DATA_DIR").map(PathBuf::from)
        }
        ("opencode", "opencode" | ".config/opencode") => non_empty("OPENCODE_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                non_empty("OPENCODE_CONFIG").and_then(|file| {
                    let parent = Path::new(&file).parent()?;
                    if parent.as_os_str().is_empty() {
                        None
                    } else {
                        Some(parent.to_path_buf())
                    }
                })
            }),
        ("pi", ".pi/agent") => non_empty("PI_CODING_AGENT_DIR").map(PathBuf::from),
        _ => None,
    }
}

fn join_rel_segments(base: &Path, rel_path: &str) -> PathBuf {
    let mut joined = base.to_path_buf();
    for segment in rel_path.split('/') {
        if !segment.is_empty() {
            joined.push(segment);
        }
    }
    joined
}

fn lookup_env_slice<'a>(vars: &'a [(String, String)], key: &str) -> Option<&'a str> {
    vars.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn required_non_empty<'a>(value: Option<&'a str>, name: &str) -> Result<&'a str, FsError> {
    value
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| FsError::Io {
            context: format!("resolve env paths: missing required variable {name}"),
        })
}

/// Deterministic file or symlink entry returned by [`walk_authored`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthoredEntry {
    /// Canonical relative path beneath the walked root.
    pub rel_path: CanonicalRelPath,
    /// Entry kind (`Regular` or `Symlink { target }`).
    pub kind: EntryKind,
}

struct WalkMatchers {
    include_files: GlobSet,
    include_dirs: GlobSet,
    skip_paths: GlobSet,
    skip_targets: GlobSet,
}

impl WalkMatchers {
    fn compile(includes: &[&str], skips: &[&str]) -> Result<Self, FsError> {
        let mut inc_files = GlobSetBuilder::new();
        let mut inc_dirs = GlobSetBuilder::new();
        let mut skip_paths = GlobSetBuilder::new();
        let mut skip_targets = GlobSetBuilder::new();

        for &raw in includes {
            let pat = raw.replace('\\', "/");
            if let Some(dir) = pat.strip_suffix('/') {
                add_glob(&mut inc_dirs, dir)?;
                add_glob(&mut inc_files, &format!("{dir}/**"))?;
            } else {
                add_glob(&mut inc_files, &pat)?;
            }
        }

        for &raw in skips {
            let pat = raw.replace('\\', "/");
            if pat.starts_with('/') {
                add_glob(&mut skip_targets, &pat)?;
                continue;
            }
            if let Some(dir) = pat.strip_suffix('/') {
                if dir.contains('/') {
                    add_glob(&mut skip_paths, dir)?;
                    add_glob(&mut skip_paths, &format!("{dir}/**"))?;
                } else {
                    add_glob(&mut skip_paths, dir)?;
                    add_glob(&mut skip_paths, &format!("{dir}/**"))?;
                    add_glob(&mut skip_paths, &format!("**/{dir}"))?;
                    add_glob(&mut skip_paths, &format!("**/{dir}/**"))?;
                }
            } else if pat.contains('/') {
                add_glob(&mut skip_paths, &pat)?;
            } else {
                add_glob(&mut skip_paths, &pat)?;
                add_glob(&mut skip_paths, &format!("**/{pat}"))?;
            }
        }

        Ok(Self {
            include_files: inc_files
                .build()
                .map_err(|_| glob_error("build include file globset"))?,
            include_dirs: inc_dirs
                .build()
                .map_err(|_| glob_error("build include dir globset"))?,
            skip_paths: skip_paths
                .build()
                .map_err(|_| glob_error("build skip path globset"))?,
            skip_targets: skip_targets
                .build()
                .map_err(|_| glob_error("build skip target globset"))?,
        })
    }

    fn is_skipped_path(&self, rel: &str) -> bool {
        self.skip_paths.is_match(rel)
    }

    fn is_skipped_target(&self, target: &str) -> bool {
        is_omarchy_stock_symlink(target) || self.skip_targets.is_match(target)
    }

    fn is_included_file(&self, rel: &str) -> bool {
        self.include_files.is_match(rel)
    }

    fn might_contain_included(&self, dir_rel: &str) -> bool {
        if self.include_dirs.is_match(dir_rel) {
            return true;
        }
        let prefix = format!("{dir_rel}/");
        // Allow descending into directories that are ancestors of explicit includes
        // such as `plugins/installed_plugins.json` or `skills/`.
        !prefix.is_empty()
    }
}

fn add_glob(builder: &mut GlobSetBuilder, pattern: &str) -> Result<(), FsError> {
    let glob = Glob::new(pattern).map_err(|_| glob_error("compile glob pattern"))?;
    builder.add(glob);
    Ok(())
}

fn glob_error(step: &str) -> FsError {
    FsError::Io {
        context: format!("walk authored: {step}"),
    }
}

fn rel_string(root: &Path, entry_path: &Path) -> Result<String, FsError> {
    let rel = entry_path.strip_prefix(root).map_err(|_| FsError::Io {
        context: "walk authored: entry escaped root prefix".to_owned(),
    })?;
    let mut parts = Vec::new();
    for component in rel.components() {
        let part = component.as_os_str().to_str().ok_or_else(|| FsError::Io {
            context: "walk authored: non-utf8 path segment".to_owned(),
        })?;
        parts.push(part);
    }
    Ok(parts.join("/"))
}

/// Walks `root` without following symlinks, keeping only user-authored entries
/// matched by `includes` and not excluded by `skips` or stock Omarchy symlinks.
///
/// Output is deterministically sorted by [`CanonicalRelPath`].
///
/// # Errors
///
/// Returns [`FsError`] if glob compilation fails, reading directory metadata or
/// symlink targets fails, or an included path violates [`CanonicalRelPath`] rules.
pub fn walk_authored(
    root: &Path,
    includes: &[&str],
    skips: &[&str],
) -> Result<Vec<AuthoredEntry>, FsError> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let root_meta = std::fs::symlink_metadata(root).map_err(|err| FsError::Io {
        context: format!("walk authored root: {:?}", err.kind()),
    })?;
    if root_meta.file_type().is_symlink() {
        return Err(FsError::SymlinkRefused);
    }
    if !root_meta.is_dir() {
        return Err(FsError::Io {
            context: "walk authored: root is not a directory".to_owned(),
        });
    }

    let matchers = WalkMatchers::compile(includes, skips)?;
    let walker = WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            let Ok(rel) = rel_string(root, entry.path()) else {
                return false;
            };
            if matchers.is_skipped_path(&rel) {
                return false;
            }
            if entry.file_type().is_dir() {
                return matchers.might_contain_included(&rel);
            }
            true
        });

    let mut results = Vec::new();
    for item in walker {
        let entry = item.map_err(|err| FsError::Io {
            context: format!("walk authored: traverse failed ({})", err.depth()),
        })?;
        if entry.depth() == 0 {
            continue;
        }
        let rel_str = rel_string(root, entry.path())?;
        if matchers.is_skipped_path(&rel_str) || !matchers.is_included_file(&rel_str) {
            continue;
        }

        let ftype = entry.file_type();
        let kind = if ftype.is_symlink() {
            let target_path = std::fs::read_link(entry.path()).map_err(|err| FsError::Io {
                context: format!("walk authored read link: {:?}", err.kind()),
            })?;
            let target = target_path
                .to_str()
                .ok_or_else(|| FsError::Io {
                    context: "walk authored: non-utf8 symlink target".to_owned(),
                })?
                .to_owned();
            if matchers.is_skipped_target(&target) {
                continue;
            }
            EntryKind::Symlink { target }
        } else if ftype.is_file() {
            EntryKind::Regular
        } else {
            continue;
        };

        let rel_path = CanonicalRelPath::parse(&rel_str).map_err(|_| FsError::Io {
            context: "walk authored: non-portable relative path".to_owned(),
        })?;
        results.push(AuthoredEntry { rel_path, kind });
    }

    results.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok(results)
}
