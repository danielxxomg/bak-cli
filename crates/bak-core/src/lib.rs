//! Pure domain layer for `bak` v2.
//!
//! This crate owns domain newtypes, credential classification policies, type-state
//! safety guards, and the three real port traits (`SafeFs`, `Scheduler`, `BundleCipher`).
//! It has zero filesystem, environment, network, CLI, or async-runtime dependencies.

/// Workspace package version exposed for diagnostics and wire envelopes.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::VERSION;

    #[test]
    fn version_is_non_empty() {
        assert_ne!(VERSION, "");
    }
}
