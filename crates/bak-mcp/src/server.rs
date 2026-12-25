//! `rmcp` stdio server handler exposing the exact 6-tool `bak` MCP surface.
//!
//! Explicitly omitted for IDPI exfiltration defense: `bak_export`, `bak_import`,
//! `bak_config`, and `bak_schedule`.

use std::sync::Arc;

use bak_core::{CanonicalRelPath, SnapshotId};
use rmcp::handler::server::common::{reject_cursor, schema_for_input};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, Implementation, JsonObject,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    ToolAnnotations,
};
use rmcp::schemars::JsonSchema;
use rmcp::service::RequestContext;
use rmcp::transport::IntoTransport;
use rmcp::{ErrorData, RoleServer, ServerHandler, serve_server};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::dto::{DiffData, ListData, RestoreData, RestorePhaseDto, SnapData, StatusData};
use crate::error::{McpError, ServiceError};
use crate::redact::{MAX_MCP_DIFF_LINES, sanitize_diff_data, sanitize_restore_data};
use crate::service::{
    BakService, DiffRequest, ListRequest, McpConfig, RestorePreviewRequest, RestoreRequest,
    SnapRequest, SnapshotRef,
};

const TOOL_STATUS: &str = "bak_status";
const TOOL_LIST: &str = "bak_list";
const TOOL_DIFF: &str = "bak_diff";
const TOOL_SNAP: &str = "bak_snap";
const TOOL_RESTORE_PREVIEW: &str = "bak_restore_preview";
const TOOL_RESTORE: &str = "bak_restore";

const DEFAULT_LIST_LIMIT: u32 = 20;
const MAX_LIST_LIMIT: u32 = 50;
const MAX_LABEL_CHARS: usize = 128;
const MAX_AGENT_CHARS: usize = 64;
const CONFIRM_TOKEN_PREFIX: &str = "ctok_";
const CONFIRM_TOKEN_HEX_LEN: usize = 16;

/// Empty input parameter object for `bak_status`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "rmcp::schemars")]
pub struct StatusParams {}

/// Input parameters for `bak_list`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "rmcp::schemars")]
pub struct ListParams {
    /// Requested page size (clamped to `1..=50`, default `20`).
    #[schemars(range(min = 1, max = 50))]
    pub limit: Option<u32>,
    /// Opaque pagination cursor from a previous `bak_list` response.
    pub cursor: Option<String>,
    /// Optional agent identifier filter.
    pub agent: Option<String>,
}

/// Input parameters for `bak_diff`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "rmcp::schemars")]
pub struct DiffParams {
    /// Baseline snapshot ID or `"live"` (defaults to the latest snapshot).
    pub from: Option<String>,
    /// Target snapshot ID or `"live"` (defaults to `"live"`).
    pub to: Option<String>,
    /// Optional canonical forward-slash relative path filter.
    pub path: Option<String>,
    /// Return metadata statistics only without diff hunks.
    pub stat: Option<bool>,
    /// Maximum lines per file hunk (clamped to `1..=200`, default `200`).
    #[schemars(range(min = 1, max = 200))]
    pub max_lines: Option<u32>,
}

/// Input parameters for `bak_snap`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "rmcp::schemars")]
pub struct SnapParams {
    /// Optional human-readable snapshot label (`1..=128` chars, no control chars).
    pub label: Option<String>,
}

/// Input parameters for `bak_restore_preview`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "rmcp::schemars")]
pub struct RestorePreviewParams {
    /// Optional target snapshot ID (defaults to the latest snapshot).
    pub snapshot_id: Option<String>,
    /// Optional subset of canonical relative paths to preview.
    pub paths: Option<Vec<String>>,
}

/// Input parameters for `bak_restore` (only registered when `allow_restore` is `true`).
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "rmcp::schemars")]
pub struct RestoreParams {
    /// Optional target snapshot ID (defaults to the latest snapshot).
    pub snapshot_id: Option<String>,
    /// Optional subset of canonical relative paths to restore.
    pub paths: Option<Vec<String>>,
    /// Fresh `ctok_<16 lowercase hex>` token minted by `bak_restore_preview`.
    pub confirm_token: String,
}

/// MCP [`ServerHandler`] bridging async `rmcp` tool calls to a sync [`BakService`].
#[derive(Clone)]
pub struct BakMcpServer {
    service: Arc<dyn BakService>,
    config: McpConfig,
    tools: Vec<Tool>,
}

impl BakMcpServer {
    /// Builds a new server handler and pre-validates all tool JSON schemas.
    ///
    /// # Errors
    ///
    /// Returns [`McpError::Schema`] if any tool input schema fails object validation.
    pub fn try_new(service: Arc<dyn BakService>, config: McpConfig) -> Result<Self, McpError> {
        let tools = build_tools(config.allow_restore)?;
        Ok(Self {
            service,
            config,
            tools,
        })
    }

    async fn handle_status(&self, args: Option<JsonObject>) -> Result<CallToolResult, ErrorData> {
        let _: StatusParams = parse_args(args)?;
        let service = Arc::clone(&self.service);
        let result = run_blocking(move || service.status()).await?;
        Ok(service_result_to_tool(result))
    }

    async fn handle_list(&self, args: Option<JsonObject>) -> Result<CallToolResult, ErrorData> {
        let params: ListParams = parse_args(args)?;
        let limit = params
            .limit
            .unwrap_or(DEFAULT_LIST_LIMIT)
            .clamp(1, MAX_LIST_LIMIT);
        let cursor = validate_optional_text(params.cursor, "cursor", 512)?;
        let agent = validate_optional_text(params.agent, "agent", MAX_AGENT_CHARS)?;
        let req = ListRequest {
            limit,
            cursor,
            agent,
        };

        let service = Arc::clone(&self.service);
        let result = run_blocking(move || service.list(req)).await?;
        let bounded = result.map(|mut data| {
            data.limit = data.limit.clamp(1, limit);
            data.snapshots.truncate(limit as usize);
            data
        });
        Ok(service_result_to_tool(bounded))
    }

    async fn handle_diff(&self, args: Option<JsonObject>) -> Result<CallToolResult, ErrorData> {
        let params: DiffParams = parse_args(args)?;
        let from = params.from.as_deref().map(parse_snapshot_ref).transpose()?;
        let to = match params.to.as_deref() {
            Some(raw) => parse_snapshot_ref(raw)?,
            None => SnapshotRef::Live,
        };
        let path = params
            .path
            .as_deref()
            .map(|raw| {
                CanonicalRelPath::parse(raw)
                    .map_err(|err| ErrorData::invalid_params(format!("invalid path: {err}"), None))
            })
            .transpose()?;
        let stat_only = params.stat.unwrap_or(false);
        let max_lines = params
            .max_lines
            .unwrap_or(MAX_MCP_DIFF_LINES)
            .clamp(1, MAX_MCP_DIFF_LINES);

        let req = DiffRequest {
            from,
            to,
            path,
            stat_only,
            max_lines,
        };
        let service = Arc::clone(&self.service);
        let result = run_blocking(move || service.diff(req)).await?;
        let sanitized = result.map(|mut data| {
            sanitize_diff_data(&mut data, max_lines);
            data
        });
        Ok(service_result_to_tool(sanitized))
    }

    async fn handle_snap(&self, args: Option<JsonObject>) -> Result<CallToolResult, ErrorData> {
        let params: SnapParams = parse_args(args)?;
        let label = validate_optional_text(params.label, "label", MAX_LABEL_CHARS)?;
        let req = SnapRequest {
            label,
            if_changed: true,
        };

        let service = Arc::clone(&self.service);
        let result = run_blocking(move || service.snap(req)).await?;
        Ok(service_result_to_tool(result))
    }

    async fn handle_restore_preview(
        &self,
        args: Option<JsonObject>,
    ) -> Result<CallToolResult, ErrorData> {
        let params: RestorePreviewParams = parse_args(args)?;
        let snapshot_id = params
            .snapshot_id
            .as_deref()
            .map(parse_snapshot_id)
            .transpose()?;
        let paths = parse_optional_paths(params.paths)?;
        let req = RestorePreviewRequest { snapshot_id, paths };

        let service = Arc::clone(&self.service);
        let result = run_blocking(move || service.restore_preview(req)).await?;
        let checked = match result {
            Ok(mut data) => {
                if data.phase == RestorePhaseDto::Preview {
                    sanitize_restore_data(&mut data);
                    Ok(data)
                } else {
                    Err(ServiceError::io(
                        "restore preview returned unexpected applied phase",
                    ))
                }
            }
            Err(err) => Err(err),
        };
        Ok(service_result_to_tool(checked))
    }

    async fn handle_restore(&self, args: Option<JsonObject>) -> Result<CallToolResult, ErrorData> {
        if !self.config.allow_restore {
            return Err(ErrorData::invalid_params(
                "tool 'bak_restore' is disabled; restart bak mcp with --allow-restore",
                None,
            ));
        }

        let params: RestoreParams = parse_args(args)?;
        validate_confirm_token(&params.confirm_token)?;
        let snapshot_id = params
            .snapshot_id
            .as_deref()
            .map(parse_snapshot_id)
            .transpose()?;
        let paths = parse_optional_paths(params.paths)?;
        let req = RestoreRequest {
            snapshot_id,
            paths,
            confirm_token: params.confirm_token,
        };

        let service = Arc::clone(&self.service);
        let result = run_blocking(move || service.restore(req)).await?;
        let checked = match result {
            Ok(mut data) => {
                if data.phase == RestorePhaseDto::Applied {
                    sanitize_restore_data(&mut data);
                    Ok(data)
                } else {
                    Err(ServiceError::io(
                        "restore execution returned unexpected preview phase",
                    ))
                }
            }
            Err(err) => Err(err),
        };
        Ok(service_result_to_tool(checked))
    }
}

impl ServerHandler for BakMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new("bak-mcp", bak_core::VERSION)
                    .with_title("bak")
                    .with_description(
                        "Local AI coding agent config history and diff server (credentials redacted).",
                    ),
            )
            .with_instructions(
                "Inspect and checkpoint AI coding agent configs via bak_status, bak_list, bak_diff, bak_snap, and bak_restore_preview. Credential contents are always redacted. bak_restore is enabled only when started with --allow-restore and always requires a fresh confirm_token.",
            )
    }

    fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<ListToolsResult, ErrorData>> + Send + '_ {
        let result = reject_cursor(request.as_ref())
            .map(|()| ListToolsResult::with_all_items(self.tools.clone()));
        std::future::ready(result)
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tools.iter().find(|tool| tool.name == name).cloned()
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        tracing::debug!(tool = %request.name, "handling mcp tool call");
        let result = match request.name.as_ref() {
            TOOL_STATUS => self.handle_status(request.arguments).await?,
            TOOL_LIST => self.handle_list(request.arguments).await?,
            TOOL_DIFF => self.handle_diff(request.arguments).await?,
            TOOL_SNAP => self.handle_snap(request.arguments).await?,
            TOOL_RESTORE_PREVIEW => self.handle_restore_preview(request.arguments).await?,
            TOOL_RESTORE => self.handle_restore(request.arguments).await?,
            _ => {
                return Err(ErrorData::invalid_params("unknown tool", None));
            }
        };
        Ok(result.into())
    }
}

/// Runs the `bak` MCP server over stdio on a dedicated single-threaded Tokio runtime.
///
/// This keeps `bak-cli`'s `fn main()` strictly synchronous; Tokio is booted only inside
/// `bak mcp`.
///
/// # Errors
///
/// Returns [`McpError`] if runtime initialization, schema validation, or transport execution fails.
pub fn serve_stdio(service: Arc<dyn BakService>, config: McpConfig) -> Result<(), McpError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .map_err(|err| McpError::RuntimeInit {
            context: err.to_string(),
        })?;
    runtime.block_on(serve_stdio_async(service, config))
}

/// Runs the `bak` MCP server over stdio inside an active Tokio runtime.
///
/// # Errors
///
/// Returns [`McpError`] if schema validation or the stdio transport session fails.
pub async fn serve_stdio_async(
    service: Arc<dyn BakService>,
    config: McpConfig,
) -> Result<(), McpError> {
    serve_transport(service, config, rmcp::transport::stdio_pipes()).await
}

/// Runs the `bak` MCP server over an arbitrary `rmcp` transport (such as `tokio::io::duplex`).
///
/// # Errors
///
/// Returns [`McpError`] if schema validation, initialization, or session shutdown fails.
pub async fn serve_transport<T, E, A>(
    service: Arc<dyn BakService>,
    config: McpConfig,
    transport: T,
) -> Result<(), McpError>
where
    T: IntoTransport<RoleServer, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    let server = BakMcpServer::try_new(service, config)?;
    let running = serve_server(server, transport)
        .await
        .map_err(|err| McpError::Transport {
            context: err.to_string(),
        })?;
    let reason = running.waiting().await.map_err(|err| McpError::TaskJoin {
        context: err.to_string(),
    })?;
    tracing::debug!(?reason, "mcp server session finished");
    Ok(())
}

fn build_tools(allow_restore: bool) -> Result<Vec<Tool>, McpError> {
    let mut tools = vec![
        build_tool::<StatusParams, StatusData>(
            TOOL_STATUS,
            "Return repository health, drift count, scheduler status, and boolean credential opt-in posture.",
            ToolAnnotations::new().read_only(true).open_world(false),
        )?,
        build_tool::<ListParams, ListData>(
            TOOL_LIST,
            "List newest-first snapshot metadata summaries (limit clamped to 1..=50).",
            ToolAnnotations::new().read_only(true).open_world(false),
        )?,
        build_tool::<DiffParams, DiffData>(
            TOOL_DIFF,
            "Compute bounded diff between snapshots or live disk. Credential files are always redacted.",
            ToolAnnotations::new().read_only(true).open_world(false),
        )?,
        build_tool::<SnapParams, SnapData>(
            TOOL_SNAP,
            "Create an idempotent local checkpoint snapshot using --if-changed semantics.",
            ToolAnnotations::new()
                .read_only(false)
                .idempotent(true)
                .open_world(false),
        )?,
        build_tool::<RestorePreviewParams, RestoreData>(
            TOOL_RESTORE_PREVIEW,
            "Preview a restore without touching live files and return a short-lived confirm_token.",
            ToolAnnotations::new().read_only(true).open_world(false),
        )?,
    ];

    if allow_restore {
        tools.push(build_tool::<RestoreParams, RestoreData>(
            TOOL_RESTORE,
            "Apply a previously previewed restore using a fresh confirm_token after taking a safety snapshot.",
            ToolAnnotations::new()
                .read_only(false)
                .destructive(true)
                .open_world(false),
        )?);
    }

    Ok(tools)
}

fn build_tool<In, Out>(
    name: &'static str,
    description: &'static str,
    annotations: ToolAnnotations,
) -> Result<Tool, McpError>
where
    In: JsonSchema + 'static,
    Out: JsonSchema + 'static,
{
    let input_schema = schema_for_input::<In>().map_err(|context| McpError::Schema {
        tool: name,
        context,
    })?;
    Ok(Tool::new(name, description, input_schema)
        .with_output_schema::<Out>()
        .annotate(annotations))
}

async fn run_blocking<F, T>(work: F) -> Result<T, ErrorData>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(work).await.map_err(|err| {
        tracing::error!(error = %err, "mcp blocking task failed");
        ErrorData::internal_error("mcp blocking task failed", None)
    })
}

fn service_result_to_tool<T: serde::Serialize>(result: Result<T, ServiceError>) -> CallToolResult {
    match result {
        Ok(data) => match serde_json::to_value(&data) {
            Ok(value) => CallToolResult::structured(value),
            Err(err) => {
                tracing::error!(error = %err, "failed to serialize tool response");
                let failure = ServiceError::io("serialize mcp tool response failed");
                CallToolResult::structured_error(serialize_service_error(&failure))
            }
        },
        Err(err) => CallToolResult::structured_error(serialize_service_error(&err)),
    }
}

fn serialize_service_error(err: &ServiceError) -> serde_json::Value {
    serde_json::to_value(err).unwrap_or_else(|_| {
        serde_json::json!({
            "code": "IO_ERROR",
            "message": "serialize mcp error failed",
            "retryable": false,
            "hint": null
        })
    })
}

fn parse_args<T: DeserializeOwned>(args: Option<JsonObject>) -> Result<T, ErrorData> {
    let value = serde_json::Value::Object(args.unwrap_or_default());
    serde_json::from_value(value)
        .map_err(|err| ErrorData::invalid_params(format!("invalid tool arguments: {err}"), None))
}

fn validate_optional_text(
    raw: Option<String>,
    field: &str,
    max_chars: usize,
) -> Result<Option<String>, ErrorData> {
    let Some(value) = raw else {
        return Ok(None);
    };
    if value.trim().is_empty()
        || value.chars().count() > max_chars
        || value.chars().any(char::is_control)
    {
        return Err(ErrorData::invalid_params(
            format!(
                "invalid {field}: must be non-empty, <= {max_chars} chars, without control characters"
            ),
            None,
        ));
    }
    Ok(Some(value))
}

fn parse_snapshot_ref(raw: &str) -> Result<SnapshotRef, ErrorData> {
    if raw == "live" {
        return Ok(SnapshotRef::Live);
    }
    parse_snapshot_id(raw).map(SnapshotRef::Snapshot)
}

fn parse_snapshot_id(raw: &str) -> Result<SnapshotId, ErrorData> {
    SnapshotId::parse(raw)
        .map_err(|err| ErrorData::invalid_params(format!("invalid snapshot_id: {err}"), None))
}

fn parse_optional_paths(
    raw_paths: Option<Vec<String>>,
) -> Result<Option<Vec<CanonicalRelPath>>, ErrorData> {
    let Some(paths) = raw_paths else {
        return Ok(None);
    };
    paths
        .iter()
        .map(|raw| {
            CanonicalRelPath::parse(raw)
                .map_err(|err| ErrorData::invalid_params(format!("invalid path: {err}"), None))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

fn validate_confirm_token(raw: &str) -> Result<(), ErrorData> {
    let rest = raw.strip_prefix(CONFIRM_TOKEN_PREFIX).ok_or_else(|| {
        ErrorData::invalid_params("confirm_token must match ctok_<16 lowercase hex>", None)
    })?;
    let valid_hex = rest.len() == CONFIRM_TOKEN_HEX_LEN
        && rest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if !valid_hex {
        return Err(ErrorData::invalid_params(
            "confirm_token must match ctok_<16 lowercase hex>",
            None,
        ));
    }
    Ok(())
}
