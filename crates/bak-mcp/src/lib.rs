//! Optional async stdio Model Context Protocol (MCP) server edge for `bak` v2.
//!
//! `tokio` and `rmcp` are confined strictly to this crate and instantiated only
//! when running `bak mcp`. Credentials are unconditionally redacted in MCP output.

pub use bak_core::VERSION;

#[cfg(test)]
mod tests {
    use super::VERSION;

    #[test]
    fn reexports_core_version() {
        assert_eq!(VERSION, bak_core::VERSION);
    }
}
