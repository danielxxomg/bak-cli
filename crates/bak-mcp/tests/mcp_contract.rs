//! Contract, security-invariant, and wire-level stdio tests for `bak-mcp`.

#![expect(
    clippy::expect_used,
    reason = "integration tests assert directly on wire responses and fixture files"
)]

use std::sync::{Arc, Mutex};

use bak_mcp::{
    BakService, DiffData, DiffRequest, DiffStatusDto, FileDiffDto, LastSnapshotDto, ListData,
    ListRequest, MAX_MCP_DIFF_PAYLOAD_BYTES, MCP_REDACTED_DIFF_MARKER, McpConfig, RestoreActionDto,
    RestoreData, RestoreFileDto, RestorePhaseDto, RestorePreviewRequest, RestoreRequest,
    SchedulerBackendDto, SchedulerStatusDto, SecurityStatusDto, ServiceError, SnapData,
    SnapRequest, SnapshotReasonDto, SnapshotSummaryDto, StatusData, StatusStateDto,
    serve_transport,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

const SAMPLE_SNAP_ID: &str = "snap_20261225T041812Z_a1b2c3d4";
const SAFETY_SNAP_ID: &str = "snap_20261225T042000Z_deadbeef";
const VALID_CONFIRM_TOKEN: &str = "ctok_0123456789abcdef";
const SECRET_MARKER: &str = "SUPER_SECRET_OAUTH_TOKEN_NEVER_LEAK";

#[derive(Default)]
struct RecordedCalls {
    last_list: Option<ListRequest>,
    last_snap: Option<SnapRequest>,
    last_diff: Option<DiffRequest>,
    restore_calls: usize,
    last_restore: Option<RestoreRequest>,
}

struct MockBakService {
    calls: Mutex<RecordedCalls>,
    include_credentials: bool,
    diff_override: Option<DiffData>,
    list_item_count: usize,
    restore_error: Option<ServiceError>,
    restore_preview_phase_override: Option<RestorePhaseDto>,
    restore_phase_override: Option<RestorePhaseDto>,
}

impl MockBakService {
    fn new() -> Self {
        Self {
            calls: Mutex::new(RecordedCalls::default()),
            include_credentials: true,
            diff_override: None,
            list_item_count: 2,
            restore_error: None,
            restore_preview_phase_override: None,
            restore_phase_override: None,
        }
    }

    fn recorded(&self) -> std::sync::MutexGuard<'_, RecordedCalls> {
        self.calls.lock().expect("mock mutex poisoned")
    }
}

impl BakService for MockBakService {
    fn status(&self) -> Result<StatusData, ServiceError> {
        Ok(StatusData {
            state: StatusStateDto::Drifted,
            tracked_agents: vec!["claude".to_owned(), "codex".to_owned()],
            drifted_count: 2,
            last_snapshot: Some(LastSnapshotDto {
                id: SAMPLE_SNAP_ID.to_owned(),
                created_at: "2026-12-25T04:18:12Z".to_owned(),
                reason: SnapshotReasonDto::Hook,
                file_count: 42,
                dedup_bytes: 12_345,
                contains_credentials: self.include_credentials,
            }),
            scheduler: SchedulerStatusDto {
                installed: true,
                backend: SchedulerBackendDto::SystemdUser,
                interval_seconds: Some(900),
                last_run_at: Some("2026-12-25T04:15:00Z".to_owned()),
                stale: false,
            },
            security: SecurityStatusDto {
                include_credentials: self.include_credentials,
                include_credentials_enabled_at: self
                    .include_credentials
                    .then(|| "2026-12-25T04:00:00Z".to_owned()),
                store_mode: "0700".to_owned(),
            },
        })
    }

    fn list(&self, req: ListRequest) -> Result<ListData, ServiceError> {
        let reported_limit = req.limit.saturating_add(50);
        self.recorded().last_list = Some(req);
        let snapshots = (0..self.list_item_count)
            .map(|idx| SnapshotSummaryDto {
                id: format!("snap_20261225T04{:02}00Z_{idx:08x}", idx % 60),
                created_at: "2026-12-25T04:18:12Z".to_owned(),
                reason: SnapshotReasonDto::Manual,
                label: Some(format!("ckpt-{idx}")),
                agents: vec!["claude".to_owned()],
                file_count: 10,
                dedup_bytes: 1024,
                contains_credentials: false,
                contains_rotating_auth: false,
            })
            .collect();
        Ok(ListData {
            limit: reported_limit,
            next_cursor: None,
            snapshots,
        })
    }

    fn diff(&self, req: DiffRequest) -> Result<DiffData, ServiceError> {
        self.recorded().last_diff = Some(req);
        if let Some(custom) = &self.diff_override {
            return Ok(custom.clone());
        }
        Ok(DiffData {
            from: Some(SAMPLE_SNAP_ID.to_owned()),
            to: "live".to_owned(),
            stat_only: false,
            max_lines: 200,
            truncated: false,
            files: vec![
                FileDiffDto {
                    path: ".claude/settings.json".to_owned(),
                    agent: Some("claude".to_owned()),
                    status: DiffStatusDto::Modified,
                    binary: false,
                    redacted: false,
                    size_bytes: Some(128),
                    sha256_prefix: Some("0123456789abcdef".to_owned()),
                    hunk: Some("@@ -1 +1 @@\n-old\n+new\n".to_owned()),
                    lines_added: 1,
                    lines_removed: 1,
                },
                FileDiffDto {
                    path: ".claude/.credentials.json".to_owned(),
                    agent: Some("claude".to_owned()),
                    status: DiffStatusDto::Modified,
                    binary: false,
                    redacted: false,
                    size_bytes: Some(256),
                    sha256_prefix: Some("fedcba9876543210".to_owned()),
                    hunk: Some(format!("@@ -1 +1 @@\n+{SECRET_MARKER}\n")),
                    lines_added: 1,
                    lines_removed: 0,
                },
                FileDiffDto {
                    path: "plugins/acme/auth.json".to_owned(),
                    agent: Some("claude".to_owned()),
                    status: DiffStatusDto::Modified,
                    binary: false,
                    redacted: false,
                    size_bytes: Some(64),
                    sha256_prefix: Some("aaaaaaaaaaaaaaaa".to_owned()),
                    hunk: Some(format!("+{SECRET_MARKER}")),
                    lines_added: 1,
                    lines_removed: 0,
                },
                FileDiffDto {
                    path: "custom/opaque.cfg".to_owned(),
                    agent: Some("codex".to_owned()),
                    status: DiffStatusDto::SkippedCredential,
                    binary: false,
                    redacted: false,
                    size_bytes: Some(32),
                    sha256_prefix: Some("bbbbbbbbbbbbbbbb".to_owned()),
                    hunk: Some(format!("+{SECRET_MARKER}")),
                    lines_added: 1,
                    lines_removed: 0,
                },
                FileDiffDto {
                    path: "custom/flagged.cfg".to_owned(),
                    agent: Some("codex".to_owned()),
                    status: DiffStatusDto::Modified,
                    binary: false,
                    redacted: true,
                    size_bytes: Some(32),
                    sha256_prefix: Some("cccccccccccccccc".to_owned()),
                    hunk: Some(format!("+{SECRET_MARKER}")),
                    lines_added: 1,
                    lines_removed: 0,
                },
                FileDiffDto {
                    path: "../.ssh/id_ed25519".to_owned(),
                    agent: None,
                    status: DiffStatusDto::Modified,
                    binary: false,
                    redacted: false,
                    size_bytes: Some(400),
                    sha256_prefix: Some("dddddddddddddddd".to_owned()),
                    hunk: Some(format!("+{SECRET_MARKER}")),
                    lines_added: 5,
                    lines_removed: 0,
                },
            ],
        })
    }

    fn snap(&self, req: SnapRequest) -> Result<SnapData, ServiceError> {
        self.recorded().last_snap = Some(req);
        Ok(SnapData {
            created: false,
            reason: SnapshotReasonDto::Manual,
            snapshot_id: Some(SAMPLE_SNAP_ID.to_owned()),
            contains_credentials: false,
            skipped_count: 3,
            dedup_bytes: 0,
        })
    }

    fn restore_preview(&self, _req: RestorePreviewRequest) -> Result<RestoreData, ServiceError> {
        Ok(RestoreData {
            phase: self
                .restore_preview_phase_override
                .unwrap_or(RestorePhaseDto::Preview),
            target_snapshot_id: SAMPLE_SNAP_ID.to_owned(),
            confirm_token: Some(VALID_CONFIRM_TOKEN.to_owned()),
            expires_at: Some("2026-12-25T04:33:12Z".to_owned()),
            safety_snapshot_id: Some(SAFETY_SNAP_ID.to_owned()),
            restored_count: 99,
            skipped_credential_count: 1,
            files: vec![
                RestoreFileDto {
                    path: ".claude/settings.json".to_owned(),
                    action: RestoreActionDto::Restore,
                    is_credential: false,
                },
                RestoreFileDto {
                    path: ".claude/.credentials.json".to_owned(),
                    action: RestoreActionDto::SkipCredential,
                    is_credential: false,
                },
            ],
            warnings: vec!["credentials excluded".to_owned()],
        })
    }

    fn restore(&self, req: RestoreRequest) -> Result<RestoreData, ServiceError> {
        {
            let mut guard = self.recorded();
            guard.restore_calls += 1;
            guard.last_restore = Some(req);
        }
        if let Some(err) = &self.restore_error {
            return Err(err.clone());
        }
        Ok(RestoreData {
            phase: self
                .restore_phase_override
                .unwrap_or(RestorePhaseDto::Applied),
            target_snapshot_id: SAMPLE_SNAP_ID.to_owned(),
            confirm_token: Some(VALID_CONFIRM_TOKEN.to_owned()),
            expires_at: Some("2026-12-25T04:33:12Z".to_owned()),
            safety_snapshot_id: Some(SAFETY_SNAP_ID.to_owned()),
            restored_count: 1,
            skipped_credential_count: 1,
            files: vec![RestoreFileDto {
                path: ".claude/settings.json".to_owned(),
                action: RestoreActionDto::Restore,
                is_credential: false,
            }],
            warnings: Vec::new(),
        })
    }
}

struct TestClient {
    reader: BufReader<tokio::io::ReadHalf<DuplexStream>>,
    writer: tokio::io::WriteHalf<DuplexStream>,
    next_id: i64,
    server_task: tokio::task::JoinHandle<Result<(), bak_mcp::McpError>>,
}

impl TestClient {
    async fn start(service: Arc<MockBakService>, config: McpConfig) -> Self {
        let (client_io, server_io) = tokio::io::duplex(128 * 1024);
        let server_task =
            tokio::spawn(async move { serve_transport(service, config, server_io).await });
        let (reader, writer) = tokio::io::split(client_io);
        let mut client = Self {
            reader: BufReader::new(reader),
            writer,
            next_id: 1,
            server_task,
        };
        let init = client
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "bak-mcp-test", "version": "1.0.0" }
                }),
            )
            .await;
        assert!(init.get("result").is_some(), "initialize failed: {init}");
        client.notify("notifications/initialized", json!({})).await;
        client
    }

    async fn notify(&mut self, method: &str, params: Value) {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let mut line = serde_json::to_string(&msg).expect("serialize notification");
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .await
            .expect("write notification");
        self.writer.flush().await.expect("flush notification");
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut line = serde_json::to_string(&msg).expect("serialize request");
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .await
            .expect("write request");
        self.writer.flush().await.expect("flush request");

        let mut response_line = String::new();
        let bytes = self
            .reader
            .read_line(&mut response_line)
            .await
            .expect("read response");
        assert!(bytes > 0, "server closed stream unexpectedly");
        let parsed: Value = serde_json::from_str(&response_line).expect("valid json-rpc response");
        assert_eq!(parsed["id"], json!(id));
        parsed
    }

    async fn list_tools(&mut self) -> Vec<Value> {
        let resp = self.request("tools/list", json!({})).await;
        assert!(resp.get("result").is_some(), "tools/list failed: {resp}");
        resp["result"]["tools"]
            .as_array()
            .expect("tools array")
            .clone()
    }

    async fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        self.request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
            }),
        )
        .await
    }

    async fn close(self) {
        drop(self.reader);
        drop(self.writer);
        let result = self.server_task.await.expect("server task join");
        assert!(result.is_ok(), "server returned error: {result:?}");
    }
}

fn load_schema_required_keys(schema_file: &str) -> Vec<String> {
    let path = format!(
        "{}/../../schemas/v1/{schema_file}",
        env!("CARGO_MANIFEST_DIR")
    );
    let raw = std::fs::read_to_string(&path).expect("read schema file");
    let schema: Value = serde_json::from_str(&raw).expect("parse schema json");
    schema["$defs"]["data"]["required"]
        .as_array()
        .expect("data required array")
        .iter()
        .map(|value| value.as_str().expect("string key").to_owned())
        .collect()
}

fn assert_required_keys_match(tool: &Value, schema_file: &str) {
    let mut expected = load_schema_required_keys(schema_file);
    expected.sort();
    let mut actual: Vec<String> = tool["outputSchema"]["required"]
        .as_array()
        .expect("tool outputSchema required array")
        .iter()
        .map(|value| value.as_str().expect("string key").to_owned())
        .collect();
    actual.sort();
    assert_eq!(actual, expected, "outputSchema mismatch for {schema_file}");
    assert_eq!(
        tool["outputSchema"]["additionalProperties"],
        json!(false),
        "outputSchema must deny additionalProperties for {schema_file}"
    );
}

#[tokio::test]
async fn list_tools_omits_restore_by_default_and_matches_schemas() {
    let service = Arc::new(MockBakService::new());
    let mut client = TestClient::start(
        service,
        McpConfig {
            allow_restore: false,
        },
    )
    .await;

    let tools = client.list_tools().await;
    assert_eq!(tools.len(), 5);

    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(
        names,
        vec![
            "bak_status",
            "bak_list",
            "bak_diff",
            "bak_snap",
            "bak_restore_preview",
        ]
    );

    for forbidden in [
        "bak_export",
        "bak_import",
        "bak_config",
        "bak_schedule",
        "bak_restore",
    ] {
        assert!(!names.contains(&forbidden), "unexpected tool {forbidden}");
    }

    for tool in &tools {
        let name = tool["name"].as_str().expect("name");
        let ann = &tool["annotations"];
        assert_eq!(ann["openWorldHint"], json!(false), "{name} openWorldHint");
        match name {
            "bak_status" => {
                assert_eq!(ann["readOnlyHint"], json!(true));
                assert_required_keys_match(tool, "status.schema.json");
            }
            "bak_list" => {
                assert_eq!(ann["readOnlyHint"], json!(true));
                assert_required_keys_match(tool, "list.schema.json");
            }
            "bak_diff" => {
                assert_eq!(ann["readOnlyHint"], json!(true));
                assert_required_keys_match(tool, "diff.schema.json");
            }
            "bak_snap" => {
                assert_eq!(ann["readOnlyHint"], json!(false));
                assert_eq!(ann["idempotentHint"], json!(true));
                assert_required_keys_match(tool, "snap.schema.json");
            }
            "bak_restore_preview" => {
                assert_eq!(ann["readOnlyHint"], json!(true));
                assert_required_keys_match(tool, "restore.schema.json");
            }
            other => panic!("unexpected tool {other}"),
        }
    }

    let cursor_err = client
        .request("tools/list", json!({ "cursor": "abc" }))
        .await;
    assert!(cursor_err.get("error").is_some(), "cursor must be rejected");

    client.close().await;
}

#[tokio::test]
async fn list_tools_includes_restore_with_destructive_annotation_when_enabled() {
    let service = Arc::new(MockBakService::new());
    let mut client = TestClient::start(
        service,
        McpConfig {
            allow_restore: true,
        },
    )
    .await;

    let tools = client.list_tools().await;
    assert_eq!(tools.len(), 6);

    let restore = tools
        .iter()
        .find(|tool| tool["name"] == "bak_restore")
        .expect("bak_restore tool present");
    assert_eq!(restore["annotations"]["openWorldHint"], json!(false));
    assert_eq!(restore["annotations"]["readOnlyHint"], json!(false));
    assert_eq!(restore["annotations"]["destructiveHint"], json!(true));
    assert_required_keys_match(restore, "restore.schema.json");

    client.close().await;
}

#[tokio::test]
async fn stdio_roundtrip_status_diff_redaction_and_omitted_tools() {
    let service = Arc::new(MockBakService::new());
    let mut client = TestClient::start(Arc::clone(&service), McpConfig::default()).await;

    let status_resp = client.call_tool("bak_status", json!({})).await;
    assert_eq!(status_resp["result"]["isError"], json!(false));
    let status = &status_resp["result"]["structuredContent"];
    assert_eq!(status["state"], json!("drifted"));
    assert_eq!(status["security"]["include_credentials"], json!(true));

    let diff_resp = client.call_tool("bak_diff", json!({})).await;
    assert_eq!(diff_resp["result"]["isError"], json!(false));
    let raw_diff = diff_resp.to_string();
    assert!(
        !raw_diff.contains(SECRET_MARKER),
        "secret leaked through bak_diff: {raw_diff}"
    );

    let files = diff_resp["result"]["structuredContent"]["files"]
        .as_array()
        .expect("diff files array");
    assert_eq!(files[0]["path"], json!(".claude/settings.json"));
    assert_eq!(files[0]["redacted"], json!(false));
    assert_eq!(files[0]["hunk"], json!("@@ -1 +1 @@\n-old\n+new\n"));

    for (idx, file) in files.iter().enumerate().skip(1) {
        assert_eq!(file["redacted"], json!(true), "file {idx} must be redacted");
        assert_eq!(
            file["hunk"],
            json!(MCP_REDACTED_DIFF_MARKER),
            "file {idx} must use canonical MCP marker"
        );
        assert_eq!(file["lines_added"], json!(0));
        assert_eq!(file["lines_removed"], json!(0));
        assert_eq!(file["sha256_prefix"], Value::Null);
    }

    let snap_resp = client
        .call_tool("bak_snap", json!({ "label": "before-refactor" }))
        .await;
    assert_eq!(snap_resp["result"]["isError"], json!(false));
    let last_snap = service.recorded().last_snap.clone().expect("snap recorded");
    assert!(
        last_snap.if_changed,
        "bak_snap must force if_changed = true"
    );
    assert_eq!(last_snap.label.as_deref(), Some("before-refactor"));

    for omitted in ["bak_export", "bak_import", "bak_config", "bak_schedule"] {
        let resp = client.call_tool(omitted, json!({})).await;
        assert!(resp.get("error").is_some(), "{omitted} must be rejected");
    }

    client.close().await;
}

#[tokio::test]
async fn diff_clips_excess_lines_and_enforces_64kib_cap() {
    let long_hunk = (0..260)
        .map(|i| format!("+line-{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let huge_hunks: Vec<FileDiffDto> = (0..6)
        .map(|idx| FileDiffDto {
            path: format!(".claude/file-{idx}.txt"),
            agent: Some("claude".to_owned()),
            status: DiffStatusDto::Modified,
            binary: false,
            redacted: false,
            size_bytes: Some(20_000),
            sha256_prefix: Some("01234567".to_owned()),
            hunk: Some(
                (0..180)
                    .map(|n| format!("+{}", "x".repeat(80) + &n.to_string()))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            lines_added: 180,
            lines_removed: 0,
        })
        .collect();

    let mut service = MockBakService::new();
    service.diff_override = Some(DiffData {
        from: Some(SAMPLE_SNAP_ID.to_owned()),
        to: "live".to_owned(),
        stat_only: false,
        max_lines: 200,
        truncated: false,
        files: std::iter::once(FileDiffDto {
            path: ".claude/long.txt".to_owned(),
            agent: Some("claude".to_owned()),
            status: DiffStatusDto::Modified,
            binary: false,
            redacted: false,
            size_bytes: Some(2_000),
            sha256_prefix: Some("11223344".to_owned()),
            hunk: Some(long_hunk),
            lines_added: 260,
            lines_removed: 0,
        })
        .chain(huge_hunks)
        .collect(),
    });
    let mut client = TestClient::start(Arc::new(service), McpConfig::default()).await;

    let resp = client
        .call_tool("bak_diff", json!({ "max_lines": 500 }))
        .await;
    assert_eq!(resp["result"]["isError"], json!(false));
    let data = &resp["result"]["structuredContent"];
    assert_eq!(data["max_lines"], json!(200));
    assert_eq!(data["truncated"], json!(true));
    let encoded_len = serde_json::to_vec(data).expect("serialize diff data").len();
    assert!(
        encoded_len <= MAX_MCP_DIFF_PAYLOAD_BYTES,
        "diff payload exceeded 64 KiB: {encoded_len}"
    );
    let first_hunk_lines = data["files"][0]["hunk"]
        .as_str()
        .expect("first hunk present")
        .lines()
        .count();
    assert_eq!(first_hunk_lines, 200);

    client.close().await;
}

#[tokio::test]
async fn list_clamps_limit_bounds_and_truncates_oversized_service_pages() {
    let mut service = MockBakService::new();
    service.list_item_count = 65;
    let service = Arc::new(service);
    let mut client = TestClient::start(Arc::clone(&service), McpConfig::default()).await;

    let zero_resp = client.call_tool("bak_list", json!({ "limit": 0 })).await;
    assert_eq!(zero_resp["result"]["isError"], json!(false));
    assert_eq!(zero_resp["result"]["structuredContent"]["limit"], json!(1));
    assert_eq!(
        zero_resp["result"]["structuredContent"]["snapshots"]
            .as_array()
            .expect("snapshots")
            .len(),
        1
    );
    assert_eq!(
        service
            .recorded()
            .last_list
            .as_ref()
            .expect("recorded")
            .limit,
        1
    );

    let big_resp = client.call_tool("bak_list", json!({ "limit": 999 })).await;
    assert_eq!(big_resp["result"]["isError"], json!(false));
    assert_eq!(big_resp["result"]["structuredContent"]["limit"], json!(50));
    assert_eq!(
        big_resp["result"]["structuredContent"]["snapshots"]
            .as_array()
            .expect("snapshots")
            .len(),
        50
    );
    assert_eq!(
        service
            .recorded()
            .last_list
            .as_ref()
            .expect("recorded")
            .limit,
        50
    );

    client.close().await;
}

#[tokio::test]
async fn restore_fails_closed_when_disabled_or_token_invalid() {
    let service = Arc::new(MockBakService::new());
    let mut disabled = TestClient::start(
        Arc::clone(&service),
        McpConfig {
            allow_restore: false,
        },
    )
    .await;

    let rejected = disabled
        .call_tool(
            "bak_restore",
            json!({ "confirm_token": VALID_CONFIRM_TOKEN }),
        )
        .await;
    assert!(
        rejected.get("error").is_some(),
        "disabled bak_restore must fail"
    );
    assert_eq!(service.recorded().restore_calls, 0);

    let preview = disabled.call_tool("bak_restore_preview", json!({})).await;
    assert_eq!(preview["result"]["isError"], json!(false));
    let pdata = &preview["result"]["structuredContent"];
    assert_eq!(pdata["phase"], json!("preview"));
    assert_eq!(pdata["safety_snapshot_id"], Value::Null);
    assert_eq!(pdata["restored_count"], json!(0));
    assert_eq!(pdata["files"][1]["is_credential"], json!(true));
    disabled.close().await;

    let mut enabled = TestClient::start(
        Arc::clone(&service),
        McpConfig {
            allow_restore: true,
        },
    )
    .await;
    for bad_token in ["", "   ", "ctok_short", "ctok_ABCDEF0123456789", "invalid"] {
        let resp = enabled
            .call_tool("bak_restore", json!({ "confirm_token": bad_token }))
            .await;
        assert!(resp.get("error").is_some(), "token {bad_token:?} must fail");
    }
    assert_eq!(service.recorded().restore_calls, 0);

    let applied = enabled
        .call_tool(
            "bak_restore",
            json!({ "confirm_token": VALID_CONFIRM_TOKEN }),
        )
        .await;
    assert_eq!(applied["result"]["isError"], json!(false));
    let adata = &applied["result"]["structuredContent"];
    assert_eq!(adata["phase"], json!("applied"));
    assert_eq!(adata["confirm_token"], Value::Null);
    assert_eq!(adata["expires_at"], Value::Null);
    assert_eq!(adata["safety_snapshot_id"], json!(SAFETY_SNAP_ID));
    assert_eq!(service.recorded().restore_calls, 1);
    enabled.close().await;
}

#[tokio::test]
async fn restore_propagates_drift_and_rejects_mismatched_phase() {
    let mut drift_service = MockBakService::new();
    drift_service.restore_error = Some(ServiceError::drift_conflict(
        "live config changed after restore preview",
    ));
    let drift_service = Arc::new(drift_service);
    let mut drift_client = TestClient::start(
        Arc::clone(&drift_service),
        McpConfig {
            allow_restore: true,
        },
    )
    .await;
    let drift_resp = drift_client
        .call_tool(
            "bak_restore",
            json!({ "confirm_token": VALID_CONFIRM_TOKEN }),
        )
        .await;
    assert_eq!(drift_resp["result"]["isError"], json!(true));
    assert_eq!(
        drift_resp["result"]["structuredContent"]["code"],
        json!("DRIFT_CONFLICT")
    );
    assert_eq!(
        drift_resp["result"]["structuredContent"]["retryable"],
        json!(true)
    );
    assert_eq!(drift_service.recorded().restore_calls, 1);
    drift_client.close().await;

    let mut bad_preview_service = MockBakService::new();
    bad_preview_service.restore_preview_phase_override = Some(RestorePhaseDto::Applied);
    let mut bad_preview_client =
        TestClient::start(Arc::new(bad_preview_service), McpConfig::default()).await;
    let bad_preview = bad_preview_client
        .call_tool("bak_restore_preview", json!({}))
        .await;
    assert_eq!(bad_preview["result"]["isError"], json!(true));
    bad_preview_client.close().await;

    let mut bad_restore_service = MockBakService::new();
    bad_restore_service.restore_phase_override = Some(RestorePhaseDto::Preview);
    let mut bad_restore_client = TestClient::start(
        Arc::new(bad_restore_service),
        McpConfig {
            allow_restore: true,
        },
    )
    .await;
    let bad_restore = bad_restore_client
        .call_tool(
            "bak_restore",
            json!({ "confirm_token": VALID_CONFIRM_TOKEN }),
        )
        .await;
    assert_eq!(bad_restore["result"]["isError"], json!(true));
    bad_restore_client.close().await;
}
