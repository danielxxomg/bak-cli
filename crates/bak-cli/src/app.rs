//! Composition-root application context wired solely from `bak-os::EnvPaths`.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use bak_cas::{FlatCasStore, format_rfc3339_utc, load_config, save_config};
use bak_core::{AppConfig, CanonicalRelPath, OsPlatform, SafeFs};
use bak_os::{EnvPaths, OsFs};

use crate::wire::{CliError, ErrorCode, WireSchedulerBackend};

const SCHEDULER_META_REL: &str = "state/scheduler.json";

/// Runtime application context holding resolved OS paths, captured env overrides, and filesystem port.
#[derive(Debug, Clone)]
pub(crate) struct AppContext {
    /// Cross-OS resolved directories and legacy v1 hint.
    pub(crate) paths: EnvPaths,
    /// Captured harness root environment overrides (`bak_os::HARNESS_OVERRIDE_ENV_VARS`).
    pub(crate) env_overrides: Vec<(String, String)>,
    /// Stateless hardened OS filesystem adapter.
    pub(crate) fs: OsFs,
}

impl AppContext {
    /// Resolves [`EnvPaths`] from the current process environment, applying
    /// explicit `BAK_CONFIG_FILE` and `BAK_STORE_DIR` overrides when non-empty.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] with `ENV_MISSING` if the home directory cannot be resolved.
    pub(crate) fn from_process() -> Result<Self, CliError> {
        let mut paths = EnvPaths::from_process().map_err(|err| {
            CliError::env_missing(
                err.to_string(),
                Some("ensure HOME (or USERPROFILE on Windows) is set".to_owned()),
            )
        })?;
        if let Some(cfg_override) = non_empty_env("BAK_CONFIG_FILE") {
            paths.config_file = PathBuf::from(cfg_override);
        }
        if let Some(store_override) = non_empty_env("BAK_STORE_DIR") {
            paths.store_dir = PathBuf::from(store_override);
        }
        let env_overrides = bak_os::HARNESS_OVERRIDE_ENV_VARS
            .iter()
            .filter_map(|&key| non_empty_env(key).map(|val| (key.to_owned(), val)))
            .collect();
        Ok(Self {
            paths,
            env_overrides,
            fs: OsFs::new(),
        })
    }

    /// Loads `bak/v2/config.toml` in strictly read-only mode (never creates or migrates).
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] if the file exists and is invalid or unreadable.
    pub(crate) fn load_config_readonly(&self) -> Result<AppConfig, CliError> {
        let Some(parent) = self.paths.config_file.parent() else {
            return Err(CliError::validation(
                "load config: config file path has no parent directory",
            ));
        };
        if !parent.exists() || !self.paths.config_file.exists() {
            return Ok(AppConfig::default());
        }
        let file_name = config_file_name(&self.paths.config_file)?;
        let root = OsFs::verify_root(parent)?;
        let rel = CanonicalRelPath::parse(file_name)
            .map_err(|err| CliError::validation(format!("load config: {err}")))?;
        load_config(&self.fs, &root, &rel).map_err(CliError::from)
    }

    /// Saves `config` atomically (`0600`) after creating its parent directory privately (`0700`).
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] on validation failure or filesystem write error.
    pub(crate) fn save_config(&self, config: &AppConfig) -> Result<(), CliError> {
        let Some(parent) = self.paths.config_file.parent() else {
            return Err(CliError::validation(
                "save config: config file path has no parent directory",
            ));
        };
        std::fs::create_dir_all(parent).map_err(|err| {
            CliError::new(
                ErrorCode::IoError,
                format!(
                    "save config: create parent directory failed ({:?})",
                    err.kind()
                ),
                false,
                None,
            )
        })?;
        let root = OsFs::verify_root(parent)?;
        self.fs.ensure_private_dir(&root, None)?;
        let file_name = config_file_name(&self.paths.config_file)?;
        let rel = CanonicalRelPath::parse(file_name)
            .map_err(|err| CliError::validation(format!("save config: {err}")))?;
        save_config(&self.fs, &root, &rel, config).map_err(CliError::from)
    }

    /// Opens the CAS store read-only if it already exists; returns `Ok(None)` if uninitialized.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] if the path exists but cannot be verified as a directory.
    pub(crate) fn open_store_readonly(&self) -> Result<Option<FlatCasStore>, CliError> {
        if !self.paths.store_dir.exists() {
            return Ok(None);
        }
        let root = OsFs::verify_root(&self.paths.store_dir)?;
        Ok(Some(FlatCasStore::new(root)))
    }

    /// Ensures `dir` exists, verifies it safely without dereferencing symlinks, and returns its [`bak_core::VerifiedRoot`].
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] if creating or verifying the directory fails.
    pub(crate) fn ensure_verified_dir(
        dir: &Path,
        context: &str,
    ) -> Result<bak_core::VerifiedRoot, CliError> {
        std::fs::create_dir_all(dir).map_err(|err| {
            CliError::new(
                ErrorCode::IoError,
                format!("{context}: create directory failed ({:?})", err.kind()),
                false,
                None,
            )
        })?;
        OsFs::verify_root(dir).map_err(CliError::from)
    }

    /// Verifies an existing directory without dereferencing symlinks.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] if the path is not a safe directory.
    pub(crate) fn verify_existing_dir(dir: &Path) -> Result<bak_core::VerifiedRoot, CliError> {
        OsFs::verify_root(dir).map_err(CliError::from)
    }

    /// Ensures `base_dir` and the parent directory of `rel_path` exist with private permissions.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] if creating or securing directories fails.
    pub(crate) fn ensure_private_parent_for<F: SafeFs>(
        base_dir: &Path,
        rel_path: &CanonicalRelPath,
        fs: &F,
        context: &str,
    ) -> Result<bak_core::VerifiedRoot, CliError> {
        let root = Self::ensure_verified_dir(base_dir, context)?;
        if let Some(parent) = rel_path.parent() {
            let parent_rel = CanonicalRelPath::parse(parent)
                .map_err(|err| CliError::validation(format!("{context}: {err}")))?;
            fs.ensure_private_dir(&root, Some(&parent_rel))?;
        }
        Ok(root)
    }

    /// Ensures the CAS store directory exists with private permissions (`0700` / user DACL)
    /// and returns a ready [`FlatCasStore`].
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] if creating or securing the store directory fails.
    pub(crate) fn ensure_store(&self) -> Result<FlatCasStore, CliError> {
        std::fs::create_dir_all(&self.paths.store_dir).map_err(|err| {
            CliError::env_missing(
                format!("ensure store directory: {:?}", err.kind()),
                Some("check permissions on the data directory or BAK_STORE_DIR".to_owned()),
            )
        })?;
        let root = OsFs::verify_root(&self.paths.store_dir)?;
        self.fs.ensure_private_dir(&root, None)?;
        Ok(FlatCasStore::new(root))
    }

    /// Reports the store directory permission mode matching `schemas/v1/status.schema.json`.
    #[must_use]
    pub(crate) fn store_mode(&self) -> String {
        if !self.paths.store_dir.exists() {
            return "unknown".to_owned();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::symlink_metadata(&self.paths.store_dir).map_or_else(
                |_| "unknown".to_owned(),
                |meta| format!("0{:03o}", meta.permissions().mode() & 0o777),
            )
        }
        #[cfg(windows)]
        {
            use bak_os::{WindowsAclStatus, inspect_private_dir_acl};
            match inspect_private_dir_acl(&self.paths.store_dir) {
                Ok(WindowsAclStatus::ProtectedUserSidOnly) => "user-sid-dacl".to_owned(),
                Ok(WindowsAclStatus::UnprotectedOrBroad) => "dacl-present-unverified".to_owned(),
                Ok(WindowsAclStatus::MissingDacl | WindowsAclStatus::Unsupported) | Err(_) => {
                    "unknown".to_owned()
                }
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            "unknown".to_owned()
        }
    }

    /// Returns the native scheduler backend tag matching `self.paths.platform`.
    #[must_use]
    pub(crate) const fn scheduler_backend(&self) -> WireSchedulerBackend {
        match self.paths.platform {
            OsPlatform::Linux => WireSchedulerBackend::SystemdUser,
            OsPlatform::MacOs => WireSchedulerBackend::Launchd,
            OsPlatform::Windows => WireSchedulerBackend::TaskScheduler,
        }
    }

    /// Reads optional scheduler interval metadata stored under `<store>/state/scheduler.json`.
    #[must_use]
    pub(crate) fn read_scheduler_meta(&self) -> Option<SchedulerMeta> {
        let store = self.open_store_readonly().ok().flatten()?;
        let rel = CanonicalRelPath::parse(SCHEDULER_META_REL).ok()?;
        let bytes = self.fs.read_file(store.root(), &rel).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Writes scheduler interval/heartbeat metadata atomically (`0600`) inside `<store>/state/`.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] if directory creation or atomic writing fails.
    pub(crate) fn write_scheduler_meta(&self, meta: &SchedulerMeta) -> Result<(), CliError> {
        let store = self.ensure_store()?;
        let state_rel = CanonicalRelPath::parse("state")
            .map_err(|err| CliError::validation(format!("write scheduler meta: {err}")))?;
        let rel = CanonicalRelPath::parse(SCHEDULER_META_REL)
            .map_err(|err| CliError::validation(format!("write scheduler meta: {err}")))?;
        let bytes = serde_json::to_vec_pretty(meta).map_err(|_| {
            CliError::new(
                ErrorCode::IoError,
                "write scheduler meta: failed to serialize json",
                false,
                None,
            )
        })?;
        self.fs.ensure_private_dir(store.root(), Some(&state_rel))?;
        self.fs.write_atomic(store.root(), &rel, &bytes, 0o600)?;
        Ok(())
    }

    /// Returns current UTC Unix timestamp in seconds.
    #[must_use]
    pub(crate) fn now_unix() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
    }

    /// Formats `include_credentials_enabled_at` using an explicit clock timestamp (`null` iff disabled).
    #[must_use]
    pub(crate) fn format_enabled_at_unix(config: &AppConfig, now_unix: i64) -> Option<String> {
        if !config.include_credentials {
            return None;
        }
        let ts = config.include_credentials_enabled_at.unwrap_or(now_unix);
        format_rfc3339_utc(ts).ok()
    }

    /// Builds an amber warning string when `include_credentials` is active using an explicit clock.
    #[must_use]
    pub(crate) fn credential_warning_at(config: &AppConfig, now_unix: i64) -> Option<String> {
        let enabled_at = Self::format_enabled_at_unix(config, now_unix)?;
        Some(format!("credentials: INCLUDED (since {enabled_at})"))
    }
}

/// Persisted metadata describing the installed scheduler cadence and last run timestamp.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct SchedulerMeta {
    /// Configured interval in seconds.
    pub(crate) interval_seconds: Option<u64>,
    /// Unix seconds timestamp of the last scheduled run.
    pub(crate) last_run_unix: Option<i64>,
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|val| !val.trim().is_empty())
}

fn config_file_name(path: &Path) -> Result<&str, CliError> {
    let file_name = path
        .file_name()
        .ok_or_else(|| CliError::validation("config file path has no file name"))?;
    file_name
        .to_str()
        .ok_or_else(|| CliError::validation("config file name is not valid utf-8"))
}
