//! Cross-OS adapters for `bak` v2: hardened filesystem operations, private ACLs,
//! `std::fs::File` locking, native OS schedulers, and isolated `TestEnv`.

pub mod fs;
pub mod paths;
pub mod scheduler;
#[cfg(any(test, feature = "test-util"))]
pub mod test_util;

pub use bak_core::VERSION;
pub use fs::{OsFs, WindowsAclStatus, inspect_private_dir_acl};
pub use paths::{AuthoredEntry, EnvPaths, HARNESS_OVERRIDE_ENV_VARS, walk_authored};
pub use scheduler::{LaunchdScheduler, NativeScheduler, SystemdUserScheduler, TaskScheduler};

#[cfg(test)]
mod tests {
    use super::VERSION;

    #[test]
    fn reexports_core_version() {
        assert_eq!(VERSION, bak_core::VERSION);
    }
}
