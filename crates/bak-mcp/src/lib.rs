//! Optional async stdio Model Context Protocol (MCP) server edge for `bak` v2.
//!
//! `tokio` and `rmcp` are confined strictly to this crate and instantiated only
//! when running `bak mcp`. Credential contents are unconditionally redacted in
//! MCP output, and `bak_export`, `bak_import`, `bak_config`, and `bak_schedule`
//! are intentionally omitted.

pub mod dto;
pub mod error;
pub mod redact;
pub mod server;
pub mod service;

pub use bak_core::VERSION;
pub use dto::{
    DiffData, DiffStatusDto, FileDiffDto, LastSnapshotDto, ListData, RestoreActionDto, RestoreData,
    RestoreFileDto, RestorePhaseDto, SchedulerBackendDto, SchedulerStatusDto, SecurityStatusDto,
    SnapData, SnapshotReasonDto, SnapshotSummaryDto, StatusData, StatusStateDto,
};
pub use error::{McpError, ServiceError, ServiceErrorCode};
pub use redact::{
    MAX_MCP_DIFF_LINES, MAX_MCP_DIFF_PAYLOAD_BYTES, MCP_REDACTED_DIFF_MARKER, is_sensitive_path,
};
pub use server::{
    BakMcpServer, DiffParams, ListParams, RestoreParams, RestorePreviewParams, SnapParams,
    StatusParams, serve_stdio, serve_stdio_async, serve_transport,
};
pub use service::{
    BakService, DiffRequest, ListRequest, McpConfig, RestorePreviewRequest, RestoreRequest,
    SnapRequest, SnapshotRef,
};

#[cfg(test)]
mod tests {
    use super::VERSION;

    #[test]
    fn reexports_core_version() {
        assert_eq!(VERSION, bak_core::VERSION);
    }
}
