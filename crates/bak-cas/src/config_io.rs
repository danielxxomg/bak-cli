//! Strictly read-only `bak/v2/config.toml` loader and explicit atomic saver.

use bak_core::{
    AppConfig, CanonicalRelPath, CoreError, FsError, SafeFs, SymlinkPolicy, VerifiedRoot,
};
use serde::{Deserialize, Serialize};

use crate::error::CasError;

const PRIVATE_CONFIG_MODE: u32 = 0o600;

/// Loads and validates `bak/v2/config.toml` without performing any writes or migrations.
///
/// Returns [`AppConfig::default`] when `rel_path` does not exist.
///
/// # Errors
///
/// Returns [`CasError`] if reading fails (other than [`FsError::NotFound`]), TOML decoding
/// fails, unknown fields are present, or [`AppConfig::validate`] rejects the values.
pub fn load_config<F: SafeFs>(
    fs: &F,
    config_root: &VerifiedRoot,
    rel_path: &CanonicalRelPath,
) -> Result<AppConfig, CasError> {
    let bytes = match fs.read_file(config_root, rel_path) {
        Ok(data) => data,
        Err(FsError::NotFound) => return Ok(AppConfig::default()),
        Err(err) => return Err(CasError::Fs(err)),
    };

    let text = std::str::from_utf8(&bytes).map_err(|_| CasError::Toml {
        context: "config file is not valid utf-8".to_owned(),
    })?;
    let dto: ConfigToml = toml::from_str(text).map_err(|_| CasError::Toml {
        context: "invalid config toml syntax or unknown field".to_owned(),
    })?;

    let config = dto.into_app_config();
    config.validate().map_err(CoreError::from)?;
    Ok(config)
}

/// Validates and atomically writes `config` to `rel_path` with owner-only (`0600`) mode.
///
/// # Errors
///
/// Returns [`CasError`] if validation, serialization, parent directory creation, or
/// atomic write fails.
pub fn save_config<F: SafeFs>(
    fs: &F,
    config_root: &VerifiedRoot,
    rel_path: &CanonicalRelPath,
    config: &AppConfig,
) -> Result<(), CasError> {
    config.validate().map_err(CoreError::from)?;
    let dto = ConfigToml::from_app_config(config);
    let rendered = toml::to_string_pretty(&dto).map_err(|_| CasError::Toml {
        context: "failed to serialize config toml".to_owned(),
    })?;

    if let Some(parent) = rel_path.parent() {
        let parent_rel = CanonicalRelPath::parse(parent).map_err(CoreError::from)?;
        fs.ensure_private_dir(config_root, Some(&parent_rel))?;
    }
    fs.write_atomic(
        config_root,
        rel_path,
        rendered.as_bytes(),
        PRIVATE_CONFIG_MODE,
    )?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ConfigToml {
    include_credentials: bool,
    include_credentials_enabled_at: Option<i64>,
    debounce_seconds: u64,
    volatile_debounce_seconds: u64,
    symlink_policy: SymlinkPolicyToml,
    extra_paths: Vec<String>,
    ignore_patterns: Vec<String>,
}

impl Default for ConfigToml {
    fn default() -> Self {
        Self::from_app_config(&AppConfig::default())
    }
}

impl ConfigToml {
    fn from_app_config(cfg: &AppConfig) -> Self {
        Self {
            include_credentials: cfg.include_credentials,
            include_credentials_enabled_at: cfg.include_credentials_enabled_at,
            debounce_seconds: cfg.debounce_seconds,
            volatile_debounce_seconds: cfg.volatile_debounce_seconds,
            symlink_policy: SymlinkPolicyToml::from_domain(cfg.symlink_policy),
            extra_paths: cfg.extra_paths.clone(),
            ignore_patterns: cfg.ignore_patterns.clone(),
        }
    }

    fn into_app_config(self) -> AppConfig {
        AppConfig {
            include_credentials: self.include_credentials,
            include_credentials_enabled_at: self.include_credentials_enabled_at,
            debounce_seconds: self.debounce_seconds,
            volatile_debounce_seconds: self.volatile_debounce_seconds,
            symlink_policy: self.symlink_policy.into_domain(),
            extra_paths: self.extra_paths,
            ignore_patterns: self.ignore_patterns,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum SymlinkPolicyToml {
    #[default]
    PlatformDefault,
    PreserveRelative,
    CopyContent,
    Skip,
}

impl SymlinkPolicyToml {
    const fn from_domain(policy: SymlinkPolicy) -> Self {
        match policy {
            SymlinkPolicy::PlatformDefault => Self::PlatformDefault,
            SymlinkPolicy::PreserveRelative => Self::PreserveRelative,
            SymlinkPolicy::CopyContent => Self::CopyContent,
            SymlinkPolicy::Skip => Self::Skip,
        }
    }

    const fn into_domain(self) -> SymlinkPolicy {
        match self {
            Self::PlatformDefault => SymlinkPolicy::PlatformDefault,
            Self::PreserveRelative => SymlinkPolicy::PreserveRelative,
            Self::CopyContent => SymlinkPolicy::CopyContent,
            Self::Skip => SymlinkPolicy::Skip,
        }
    }
}
