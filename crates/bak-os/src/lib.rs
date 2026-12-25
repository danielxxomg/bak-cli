//! Cross-OS adapters for `bak` v2: hardened filesystem operations, private ACLs,
//! `std::fs::File` locking, native OS schedulers, and isolated `TestEnv`.

pub use bak_core::VERSION;

#[cfg(test)]
mod tests {
    use super::VERSION;

    #[test]
    fn reexports_core_version() {
        assert_eq!(VERSION, bak_core::VERSION);
    }
}
