//! Content-addressed storage, manifest persistence, unified diffs, export secret
//! scanning, and `age` bundle encryption for `bak` v2.

pub use bak_core::VERSION;

#[cfg(test)]
mod tests {
    use super::VERSION;

    #[test]
    fn reexports_core_version() {
        assert_eq!(VERSION, bak_core::VERSION);
    }
}
