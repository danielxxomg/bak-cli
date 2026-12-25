//! Pure application configuration model and read-only validation.

use crate::error::ConfigError;
use crate::types::CanonicalRelPath;

/// Maximum allowed debounce interval in seconds (24 hours).
pub const MAX_DEBOUNCE_SECONDS: u64 = 86_400;

/// Policy governing how symlinks are restored or imported across platforms.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum SymlinkPolicy {
    /// Preserve relative symlinks on Unix; copy content or prompt on Windows.
    #[default]
    PlatformDefault,
    /// Always recreate validated relative symlinks.
    PreserveRelative,
    /// Materialize symlink targets as regular copies.
    CopyContent,
    /// Skip symlink entries completely.
    Skip,
}

/// Validated `bak/v2/config.toml` domain model.
///
/// Config loading in outer layers must remain strictly read-only and never
/// write migrations during read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppConfig {
    /// Opt-in flag allowing Tier-1 credential files in local snapshots (`false` by default).
    pub include_credentials: bool,
    /// Optional Unix timestamp recording when credential opt-in was enabled.
    pub include_credentials_enabled_at: Option<i64>,
    /// Debounce window in seconds for ordinary hook snapshots.
    pub debounce_seconds: u64,
    /// Extended debounce window in seconds for volatile JSON targets such as `.claude.json`.
    pub volatile_debounce_seconds: u64,
    /// Cross-OS symlink handling policy.
    pub symlink_policy: SymlinkPolicy,
    /// Additional user-configured relative paths to include.
    pub extra_paths: Vec<String>,
    /// Additional user-configured ignore patterns.
    pub ignore_patterns: Vec<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            include_credentials: false,
            include_credentials_enabled_at: None,
            debounce_seconds: 60,
            volatile_debounce_seconds: 900,
            symlink_policy: SymlinkPolicy::PlatformDefault,
            extra_paths: Vec::new(),
            ignore_patterns: Vec::new(),
        }
    }
}

impl AppConfig {
    /// Validates configuration invariants without mutating state.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if debounce intervals, timestamps, extra paths,
    /// or ignore patterns are invalid.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.debounce_seconds == 0 || self.debounce_seconds > MAX_DEBOUNCE_SECONDS {
            return Err(ConfigError::InvalidDebounce {
                max: MAX_DEBOUNCE_SECONDS,
            });
        }
        if self.volatile_debounce_seconds == 0
            || self.volatile_debounce_seconds > MAX_DEBOUNCE_SECONDS
        {
            return Err(ConfigError::InvalidVolatileDebounce {
                max: MAX_DEBOUNCE_SECONDS,
            });
        }
        if matches!(self.include_credentials_enabled_at, Some(ts) if ts < 0) {
            return Err(ConfigError::InvalidCredentialTimestamp);
        }
        for path in &self.extra_paths {
            CanonicalRelPath::parse(path).map_err(ConfigError::InvalidExtraPath)?;
        }
        for pattern in &self.ignore_patterns {
            if pattern.is_empty() || pattern.chars().any(char::is_control) {
                return Err(ConfigError::InvalidIgnorePattern);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_should_disable_credentials_and_validate() {
        let cfg = AppConfig::default();
        assert!(!cfg.include_credentials);
        assert_eq!(cfg.include_credentials_enabled_at, None);
        assert_eq!(cfg.debounce_seconds, 60);
        assert_eq!(cfg.volatile_debounce_seconds, 900);
        assert_eq!(cfg.symlink_policy, SymlinkPolicy::PlatformDefault);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn validate_should_reject_zero_or_absurd_debounce() {
        let zero = AppConfig {
            debounce_seconds: 0,
            ..AppConfig::default()
        };
        assert!(matches!(
            zero.validate(),
            Err(ConfigError::InvalidDebounce { .. })
        ));

        let huge = AppConfig {
            volatile_debounce_seconds: MAX_DEBOUNCE_SECONDS + 1,
            ..AppConfig::default()
        };
        assert!(matches!(
            huge.validate(),
            Err(ConfigError::InvalidVolatileDebounce { .. })
        ));
    }

    #[test]
    fn validate_should_reject_traversal_in_extra_paths() {
        let cfg = AppConfig {
            extra_paths: vec!["../escape.json".to_owned()],
            ..AppConfig::default()
        };
        assert!(matches!(
            cfg.validate(),
            Err(ConfigError::InvalidExtraPath(_))
        ));
    }

    #[test]
    fn validate_should_reject_negative_timestamp_and_empty_ignore_pattern() {
        let bad_ts = AppConfig {
            include_credentials_enabled_at: Some(-1),
            ..AppConfig::default()
        };
        assert_eq!(
            bad_ts.validate(),
            Err(ConfigError::InvalidCredentialTimestamp)
        );

        let bad_pat = AppConfig {
            ignore_patterns: vec![String::new()],
            ..AppConfig::default()
        };
        assert_eq!(bad_pat.validate(), Err(ConfigError::InvalidIgnorePattern));
    }
}
