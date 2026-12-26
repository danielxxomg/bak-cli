//! Cross-OS adapters for `bak` v2: hardened filesystem operations, private ACLs,
//! `std::fs::File` locking, native OS schedulers, and isolated `TestEnv`.

pub mod fs;
pub mod paths;
pub mod scheduler;
#[cfg(any(test, feature = "test-util"))]
pub mod test_util;
pub mod tty;

pub use bak_core::VERSION;
pub use fs::{OsFs, WindowsAclStatus, inspect_private_dir_acl};
pub use paths::{AuthoredEntry, EnvPaths, HARNESS_OVERRIDE_ENV_VARS, walk_authored};
pub use scheduler::{LaunchdScheduler, NativeScheduler, SystemdUserScheduler, TaskScheduler};
pub use tty::{
    MAX_PASSPHRASE_BYTES, TtyError, confirm_passphrase, confirm_passphrase_from, prompt_passphrase,
    read_passphrase_from,
};

#[cfg(test)]
mod tests {
    use super::VERSION;

    #[test]
    fn reexports_core_version() {
        assert_eq!(VERSION, bak_core::VERSION);
    }
}
