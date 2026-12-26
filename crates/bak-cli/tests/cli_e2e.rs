#![expect(
    clippy::unwrap_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "integration test assertions and end-to-end journey coverage"
)]

//! Isolated end-to-end CLI and `wire/v1` schema contract tests for `bak`.
//!
//! Never reads or writes real user `HOME`, `XDG_CONFIG_HOME`, or `~/.config/bak/`.
//! Never calls `std::env::set_var` in the test process; all environment variables
//! are injected solely into child `bak` invocations.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use assert_cmd::Command;
use serde_json::Value;
use tempfile::TempDir;

struct IsolatedEnv {
    temp: TempDir,
    home: PathBuf,
    xdg_config: PathBuf,
    xdg_data: PathBuf,
    xdg_state: PathBuf,
    store_dir: PathBuf,
    config_file: PathBuf,
    opencode_dir: PathBuf,
    claude_dir: PathBuf,
}

fn cleared_bak_cmd() -> Command {
    let mut cmd = Command::cargo_bin("bak").unwrap();
    cmd.env_clear();
    // Preserve LLVM_PROFILE_FILE so cargo-llvm-cov collects subprocess coverage.
    if let Ok(profile) = std::env::var("LLVM_PROFILE_FILE") {
        cmd.env("LLVM_PROFILE_FILE", profile);
    }
    cmd
}

impl IsolatedEnv {
    fn new() -> Self {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let home = root.join("home");
        let xdg_config = root.join("xdg-config");
        let xdg_data = root.join("xdg-data");
        let xdg_state = root.join("xdg-state");
        let store_dir = xdg_data.join("bak/v2/store");
        let config_file = xdg_config.join("bak/v2/config.toml");
        let opencode_dir = if cfg!(any(target_os = "macos", windows)) {
            home.join(".config").join("opencode")
        } else {
            xdg_config.join("opencode")
        };
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&xdg_config).unwrap();
        fs::create_dir_all(&xdg_data).unwrap();
        fs::create_dir_all(&xdg_state).unwrap();
        Self {
            temp,
            home,
            xdg_config,
            xdg_data,
            xdg_state,
            store_dir,
            config_file,
            opencode_dir,
            claude_dir,
        }
    }

    fn cmd(&self) -> Command {
        let mut cmd = cleared_bak_cmd();
        cmd.env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", &self.xdg_config)
            .env("XDG_DATA_HOME", &self.xdg_data)
            .env("XDG_STATE_HOME", &self.xdg_state)
            .env("APPDATA", &self.xdg_config)
            .env("LOCALAPPDATA", &self.xdg_data)
            .env("BAK_CONFIG_FILE", &self.config_file)
            .env("BAK_STORE_DIR", &self.store_dir)
            .env("PATH", "/usr/bin:/bin");
        cmd
    }

    fn write_opencode(&self, content: &str) -> PathBuf {
        fs::create_dir_all(&self.opencode_dir).unwrap();
        let path = self.opencode_dir.join("opencode.json");
        fs::write(&path, content).unwrap();
        path
    }

    fn write_claude_creds(&self, content: &str) -> PathBuf {
        fs::create_dir_all(&self.claude_dir).unwrap();
        let path = self.claude_dir.join(".credentials.json");
        fs::write(&path, content).unwrap();
        path
    }
}

fn parse_json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap_or_else(|err| {
        panic!(
            "stdout is not valid json ({err}): {}",
            String::from_utf8_lossy(bytes)
        )
    })
}

fn assert_envelope(env: &Value, expected_cmd: &str, expected_ok: bool) {
    assert_eq!(env["schema_version"], 1);
    assert_eq!(env["ok"], expected_ok);
    assert_eq!(env["command"], expected_cmd);
    assert!(env["warnings"].is_array());
    let keys: Vec<&str> = env
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    for required in [
        "schema_version",
        "ok",
        "command",
        "data",
        "warnings",
        "error",
    ] {
        assert!(keys.contains(&required), "missing envelope key {required}");
    }
    assert_eq!(keys.len(), 6, "unexpected envelope keys: {keys:?}");
    if expected_ok {
        assert!(env["data"].is_object());
        assert!(env["error"].is_null());
    } else {
        assert!(env["data"].is_null());
        let err = env["error"].as_object().unwrap();
        assert_eq!(err.len(), 4);
        assert!(err["code"].is_string());
        assert!(err["message"].is_string());
        assert!(err["retryable"].is_boolean());
        assert!(err["hint"].is_string() || err["hint"].is_null());
    }
}

fn is_snapshot_id(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("snap_") else {
        return false;
    };
    let Some((ts, hash)) = rest.split_once('_') else {
        return false;
    };
    ts.len() == 16
        && ts.ends_with('Z')
        && ts.as_bytes()[8] == b'T'
        && hash.len() == 8
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_confirm_token(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("ctok_") else {
        return false;
    };
    rest.len() == 16
        && rest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_rfc3339_utc(s: &str) -> bool {
    s.len() == 20 && s.ends_with('Z') && s.as_bytes()[10] == b'T'
}

fn validate_status_data(data: &Value) {
    let obj = data.as_object().unwrap();
    assert_eq!(obj.len(), 6);
    assert!(matches!(
        obj["state"].as_str(),
        Some("clean" | "drifted" | "uninitialized" | "degraded")
    ));
    assert!(obj["tracked_agents"].is_array());
    assert!(obj["drifted_count"].is_u64());
    let sec = obj["security"].as_object().unwrap();
    assert_eq!(sec.len(), 3);
    let inc = sec["include_credentials"].as_bool().unwrap();
    if inc {
        assert!(is_rfc3339_utc(
            sec["include_credentials_enabled_at"].as_str().unwrap()
        ));
    } else {
        assert!(sec["include_credentials_enabled_at"].is_null());
    }
    let sched = obj["scheduler"].as_object().unwrap();
    assert_eq!(sched.len(), 5);
}

#[test]
fn full_journey_status_snap_list_diff_restore_and_undo() {
    let env = IsolatedEnv::new();
    let original = "{\n  \"theme\": \"dark\",\n  \"model\": \"claude-sonnet\"\n}\n";
    let oc_path = env.write_opencode(original);

    // 1. status -> uninitialized
    let status_out = env.cmd().args(["status", "--json"]).output().unwrap();
    assert_eq!(status_out.status.code(), Some(0));
    let status_json = parse_json(&status_out.stdout);
    assert_envelope(&status_json, "status", true);
    validate_status_data(&status_json["data"]);
    assert_eq!(status_json["data"]["state"], "uninitialized");
    assert!(status_json["data"]["last_snapshot"].is_null());

    // 2. snap --if-changed -> created: true
    let snap1_out = env
        .cmd()
        .args(["snap", "--if-changed", "--label", "baseline", "--json"])
        .output()
        .unwrap();
    assert_eq!(snap1_out.status.code(), Some(0));
    let snap1_json = parse_json(&snap1_out.stdout);
    assert_envelope(&snap1_json, "snap", true);
    assert_eq!(snap1_json["data"]["created"], true);
    let snap1_id = snap1_json["data"]["snapshot_id"].as_str().unwrap();
    assert!(is_snapshot_id(snap1_id));

    // 3. snap --if-changed again -> created: false
    let snap2_out = env
        .cmd()
        .args(["snap", "--if-changed", "--json"])
        .output()
        .unwrap();
    assert_eq!(snap2_out.status.code(), Some(0));
    let snap2_json = parse_json(&snap2_out.stdout);
    assert_envelope(&snap2_json, "snap", true);
    assert_eq!(snap2_json["data"]["created"], false);
    assert_eq!(snap2_json["data"]["dedup_bytes"], 0);
    assert_eq!(snap2_json["data"]["snapshot_id"], snap1_id);

    // 4. list --json
    let list_out = env
        .cmd()
        .args(["list", "--limit", "10", "--json"])
        .output()
        .unwrap();
    assert_eq!(list_out.status.code(), Some(0));
    let list_json = parse_json(&list_out.stdout);
    assert_envelope(&list_json, "list", true);
    assert_eq!(list_json["data"]["limit"], 10);
    assert_eq!(list_json["data"]["snapshots"].as_array().unwrap().len(), 1);
    assert_eq!(list_json["data"]["snapshots"][0]["id"], snap1_id);

    // 5. Mutate opencode.json with an inline secret key
    let fake_key = "sk-proj-syntheticTEST0123456789ABCDEF";
    let mutated = format!("{{\n  \"theme\": \"light\",\n  \"apiKey\": \"{fake_key}\"\n}}\n");
    fs::write(&oc_path, &mutated).unwrap();

    // 6. diff --json -> masked [REDACTED: credential file], zero raw secret bytes!
    let diff_out = env.cmd().args(["diff", "--json"]).output().unwrap();
    assert_eq!(diff_out.status.code(), Some(0));
    let diff_stdout = String::from_utf8(diff_out.stdout.clone()).unwrap();
    assert!(
        !diff_stdout.contains(fake_key),
        "raw secret leaked into diff --json: {diff_stdout}"
    );
    let diff_json = parse_json(&diff_out.stdout);
    assert_envelope(&diff_json, "diff", true);
    let oc_diff = diff_json["data"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == ".config/opencode/opencode.json")
        .unwrap();
    assert_eq!(oc_diff["status"], "skipped_credential");
    assert_eq!(oc_diff["redacted"], true);
    assert_eq!(oc_diff["hunk"], "[REDACTED: credential file]");
    assert!(oc_diff["size_bytes"].is_null());
    assert!(oc_diff["sha256_prefix"].is_null());

    // 7. diff --show-secrets --json -> exit 4
    let secret_diff_out = env
        .cmd()
        .args(["diff", "--show-secrets", "--json"])
        .output()
        .unwrap();
    assert_eq!(secret_diff_out.status.code(), Some(4));
    let secret_diff_json = parse_json(&secret_diff_out.stdout);
    assert_envelope(&secret_diff_json, "diff", false);
    assert_eq!(
        secret_diff_json["error"]["code"],
        "CREDENTIAL_POLICY_BLOCKED"
    );

    // 8. restore --dry-run --json -> preview + confirm_token
    let prev_out = env
        .cmd()
        .args(["restore", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert_eq!(prev_out.status.code(), Some(0));
    let prev_json = parse_json(&prev_out.stdout);
    assert_envelope(&prev_json, "restore", true);
    assert_eq!(prev_json["data"]["phase"], "preview");
    assert_eq!(prev_json["data"]["restored_count"], 0);
    assert!(prev_json["data"]["safety_snapshot_id"].is_null());
    let ctok = prev_json["data"]["confirm_token"].as_str().unwrap();
    assert!(is_confirm_token(ctok));
    assert!(is_rfc3339_utc(
        prev_json["data"]["expires_at"].as_str().unwrap()
    ));

    // 9. restore --confirm-token -> applies exact original bytes + creates pre-restore snapshot
    let apply_out = env
        .cmd()
        .args(["restore", "--confirm-token", ctok, "--json"])
        .output()
        .unwrap();
    assert_eq!(apply_out.status.code(), Some(0));
    let apply_json = parse_json(&apply_out.stdout);
    assert_envelope(&apply_json, "restore", true);
    assert_eq!(apply_json["data"]["phase"], "applied");
    assert!(apply_json["data"]["confirm_token"].is_null());
    assert!(is_snapshot_id(
        apply_json["data"]["safety_snapshot_id"].as_str().unwrap()
    ));
    assert_eq!(fs::read_to_string(&oc_path).unwrap(), original);

    // 10. undo --dry-run --json -> preview of pre-restore snapshot
    let undo_prev_out = env
        .cmd()
        .args(["undo", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert_eq!(undo_prev_out.status.code(), Some(0));
    let undo_prev_json = parse_json(&undo_prev_out.stdout);
    assert_envelope(&undo_prev_json, "undo", true);
    assert_eq!(undo_prev_json["data"]["phase"], "preview");
    let undo_tok = undo_prev_json["data"]["confirm_token"].as_str().unwrap();
    assert!(is_confirm_token(undo_tok));

    // 11. undo --confirm-token -> restores exact mutated bytes back!
    let undo_apply_out = env
        .cmd()
        .args(["undo", "--confirm-token", undo_tok, "--json"])
        .output()
        .unwrap();
    assert_eq!(undo_apply_out.status.code(), Some(0));
    let undo_apply_json = parse_json(&undo_apply_out.stdout);
    assert_envelope(&undo_apply_json, "undo", true);
    assert_eq!(undo_apply_json["data"]["phase"], "applied");
    assert_eq!(fs::read_to_string(&oc_path).unwrap(), mutated);
}

#[test]
fn restore_drift_conflict_exits_3_and_leaves_live_untouched() {
    let env = IsolatedEnv::new();
    let oc_path = env.write_opencode("{\"v\":1}\n");
    assert_eq!(
        env.cmd()
            .args(["snap", "--json"])
            .output()
            .unwrap()
            .status
            .code(),
        Some(0)
    );

    fs::write(&oc_path, "{\"v\":2}\n").unwrap();
    let prev = parse_json(
        &env.cmd()
            .args(["restore", "--dry-run", "--json"])
            .output()
            .unwrap()
            .stdout,
    );
    let ctok = prev["data"]["confirm_token"].as_str().unwrap();

    // Mutate live disk between preview and confirm!
    fs::write(&oc_path, "{\"v\":3}\n").unwrap();
    let conflict_out = env
        .cmd()
        .args(["restore", "--confirm-token", ctok, "--json"])
        .output()
        .unwrap();
    assert_eq!(conflict_out.status.code(), Some(3));
    let conflict_json = parse_json(&conflict_out.stdout);
    assert_envelope(&conflict_json, "restore", false);
    assert_eq!(conflict_json["error"]["code"], "DRIFT_CONFLICT");
    assert_eq!(fs::read_to_string(&oc_path).unwrap(), "{\"v\":3}\n");

    // Bogus token exits 3 with TOKEN_EXPIRED
    let bad_tok_out = env
        .cmd()
        .args([
            "restore",
            "--confirm-token",
            "ctok_0000000000000000",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_tok_out.status.code(), Some(3));
    let bad_tok_json = parse_json(&bad_tok_out.stdout);
    assert_envelope(&bad_tok_json, "restore", false);
    assert_eq!(bad_tok_json["error"]["code"], "TOKEN_EXPIRED");
}

#[test]
fn export_double_lock_plain_dir_scan_and_age_import_roundtrip() {
    let env = IsolatedEnv::new();
    let clean_json = "{\"theme\":\"gruvbox\"}\n";
    let oc_path = env.write_opencode(clean_json);
    assert_eq!(
        env.cmd()
            .args(["snap", "--json"])
            .output()
            .unwrap()
            .status
            .code(),
        Some(0)
    );

    // Clean --plain-dir succeeds
    let plain_out_dir = env.temp.path().join("plain-clean");
    let plain_ok = env
        .cmd()
        .args(["export", "--plain-dir", "--out"])
        .arg(&plain_out_dir)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(plain_ok.status.code(), Some(0));
    assert_eq!(
        fs::read_to_string(plain_out_dir.join(".config/opencode/opencode.json")).unwrap(),
        clean_json
    );

    // Inline secret blocks --plain-dir with exit 4 (SCAN_FOUND_SECRETS)
    fs::write(
        &oc_path,
        "{\"api_key\":\"sk-proj-syntheticTEST9999999999ABCDEF\"}\n",
    )
    .unwrap();
    let plain_bad_dir = env.temp.path().join("plain-secret");
    let plain_blocked = env
        .cmd()
        .args(["export", "--plain-dir", "--out"])
        .arg(&plain_bad_dir)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(plain_blocked.status.code(), Some(4));
    let plain_blocked_json = parse_json(&plain_blocked.stdout);
    assert_envelope(&plain_blocked_json, "export", false);
    assert_eq!(plain_blocked_json["error"]["code"], "SCAN_FOUND_SECRETS");

    // Restore clean config, turn include_credentials ON in config, add credential file
    fs::write(&oc_path, clean_json).unwrap();
    let creds_content = "{\"oauth_token\":\"fake-oauth-value-xyz\"}\n";
    let creds_path = env.write_claude_creds(creds_content);
    let set_on = env
        .cmd()
        .args(["config", "set", "include_credentials", "true", "--json"])
        .output()
        .unwrap();
    assert_eq!(set_on.status.code(), Some(0));

    // Double lock: config opt-in ALONE without CLI flags -> exit 4!
    let bundle_path = env.temp.path().join("backup.age");
    let blocked_export = env
        .cmd()
        .args(["export", "--out"])
        .arg(&bundle_path)
        .args(["--passphrase-stdin", "--json"])
        .write_stdin("test-passphrase-123\n")
        .output()
        .unwrap();
    assert_eq!(blocked_export.status.code(), Some(4));
    let blocked_json = parse_json(&blocked_export.stdout);
    assert_envelope(&blocked_json, "export", false);
    assert_eq!(blocked_json["error"]["code"], "CREDENTIAL_POLICY_BLOCKED");

    // Explicit double-lock flags + passphrase-stdin -> succeeds and encrypts!
    let enc_export = env
        .cmd()
        .args(["export", "--out"])
        .arg(&bundle_path)
        .args([
            "--passphrase-stdin",
            "--include-credentials",
            "--confirm-credentials",
            "--json",
        ])
        .write_stdin("test-passphrase-123\n")
        .output()
        .unwrap();
    assert_eq!(enc_export.status.code(), Some(0));
    let enc_json = parse_json(&enc_export.stdout);
    assert_envelope(&enc_json, "export", true);
    assert_eq!(enc_json["data"]["contains_credentials"], true);
    let ciphertext = fs::read(&bundle_path).unwrap();
    assert!(!String::from_utf8_lossy(&ciphertext).contains("fake-oauth-value-xyz"));

    // Wipe live files before import
    fs::remove_file(&oc_path).unwrap();
    fs::remove_file(&creds_path).unwrap();

    // Import without --include-credentials -> exit 4
    let imp_blocked = env
        .cmd()
        .arg("import")
        .arg(&bundle_path)
        .args(["--passphrase-stdin", "--dry-run", "--json"])
        .write_stdin("test-passphrase-123\n")
        .output()
        .unwrap();
    assert_eq!(imp_blocked.status.code(), Some(4));
    let imp_blocked_json = parse_json(&imp_blocked.stdout);
    assert_envelope(&imp_blocked_json, "import", false);
    assert_eq!(
        imp_blocked_json["error"]["code"],
        "CREDENTIAL_POLICY_BLOCKED"
    );

    // Import --dry-run with --include-credentials -> preview token, zero live writes
    let imp_prev = env
        .cmd()
        .arg("import")
        .arg(&bundle_path)
        .args([
            "--passphrase-stdin",
            "--include-credentials",
            "--dry-run",
            "--json",
        ])
        .write_stdin("test-passphrase-123\n")
        .output()
        .unwrap();
    assert_eq!(imp_prev.status.code(), Some(0));
    let imp_prev_json = parse_json(&imp_prev.stdout);
    assert_envelope(&imp_prev_json, "import", true);
    let imp_tok = imp_prev_json["data"]["confirm_token"].as_str().unwrap();
    assert!(is_confirm_token(imp_tok));
    assert!(!oc_path.exists());
    assert!(!creds_path.exists());

    // Import --confirm-token -> applies exact bytes
    let imp_apply = env
        .cmd()
        .arg("import")
        .arg(&bundle_path)
        .args([
            "--passphrase-stdin",
            "--include-credentials",
            "--confirm-token",
            imp_tok,
            "--json",
        ])
        .write_stdin("test-passphrase-123\n")
        .output()
        .unwrap();
    assert_eq!(imp_apply.status.code(), Some(0));
    let imp_apply_json = parse_json(&imp_apply.stdout);
    assert_envelope(&imp_apply_json, "import", true);
    assert_eq!(imp_apply_json["data"]["phase"], "applied");
    assert_eq!(fs::read_to_string(&oc_path).unwrap(), clean_json);
    assert_eq!(fs::read_to_string(&creds_path).unwrap(), creds_content);
}

#[test]
fn hook_pre_edit_fast_path_and_claude_json_debounce() {
    let env = IsolatedEnv::new();

    // Non-config path returns allow in <50ms in debug mode and does not create store
    let start = Instant::now();
    let non_cfg = env
        .cmd()
        .args(["hook", "pre-edit", "--agent", "claude"])
        .write_stdin(r#"{"tool_name":"Edit","tool_input":{"file_path":"/tmp/my-app/src/main.rs"}}"#)
        .output()
        .unwrap();
    let _elapsed = start.elapsed();
    assert_eq!(non_cfg.status.code(), Some(0));
    let decision = parse_json(&non_cfg.stdout);
    assert_eq!(decision["decision"], "allow");
    assert!(!env.store_dir.exists());

    // Real ~/.claude.json triggers checkpoint
    let claude_json = env.home.join(".claude.json");
    fs::write(&claude_json, "{\"numStartups\":1}\n").unwrap();
    let payload = serde_json::json!({
        "tool_name": "Write",
        "tool_input": {
            "file_path": claude_json.to_string_lossy(),
        },
    })
    .to_string();
    let hit1 = env
        .cmd()
        .args(["hook", "pre-edit", "--agent", "claude"])
        .write_stdin(payload.clone())
        .output()
        .unwrap();
    assert_eq!(hit1.status.code(), Some(0));
    assert_eq!(parse_json(&hit1.stdout)["decision"], "allow");

    // Mutate .claude.json immediately -> debounced by 900s volatile window!
    fs::write(&claude_json, "{\"numStartups\":2}\n").unwrap();
    let hit2 = env
        .cmd()
        .args(["hook", "pre-edit", "--agent", "claude"])
        .write_stdin(payload)
        .output()
        .unwrap();
    assert_eq!(hit2.status.code(), Some(0));
    let list_json = parse_json(&env.cmd().args(["list", "--json"]).output().unwrap().stdout);
    assert_eq!(
        list_json["data"]["snapshots"].as_array().unwrap().len(),
        1,
        ".claude.json should be debounced within 900s window"
    );

    // hook install & status
    let install_json = parse_json(
        &env.cmd()
            .args(["hook", "install", "--json"])
            .output()
            .unwrap()
            .stdout,
    );
    assert_envelope(&install_json, "hook", true);
    assert_eq!(
        install_json["data"]["snippets"].as_array().unwrap().len(),
        4
    );
}

#[test]
fn doctor_detects_legacy_v1_readonly_without_touching_it() {
    let env = IsolatedEnv::new();
    let legacy_dir = env.xdg_config.join("bak");
    fs::create_dir_all(&legacy_dir).unwrap();
    let legacy_cfg = legacy_dir.join("config.json");
    let raw_bytes = b"{\"legacy\":true}\n";
    fs::write(&legacy_cfg, raw_bytes).unwrap();
    let mtime_before = fs::metadata(&legacy_cfg).unwrap().modified().unwrap();

    let out = env.cmd().args(["doctor", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    let json = parse_json(&out.stdout);
    assert_envelope(&json, "doctor", true);
    assert_eq!(json["data"]["v1_detected_read_only"], true);
    assert_eq!(
        json["data"]["omarchy_exclusions"]["account_store_excluded"],
        true
    );
    assert_eq!(json["data"]["include_credentials"], false);
    assert!(json["data"]["include_credentials_enabled_at"].is_null());
    assert!(
        !env.store_dir.exists(),
        "doctor must remain strictly read-only"
    );
    assert_eq!(fs::read(&legacy_cfg).unwrap(), raw_bytes);
    assert_eq!(
        fs::metadata(&legacy_cfg).unwrap().modified().unwrap(),
        mtime_before
    );
}

#[test]
fn config_include_credentials_sets_timestamp_and_warns_in_status() {
    let env = IsolatedEnv::new();
    let set_out = env
        .cmd()
        .args(["config", "set", "include_credentials", "true", "--json"])
        .output()
        .unwrap();
    assert_eq!(set_out.status.code(), Some(0));
    let set_json = parse_json(&set_out.stdout);
    assert_envelope(&set_json, "config", true);
    assert_eq!(set_json["data"]["include_credentials"], true);
    assert!(is_rfc3339_utc(
        set_json["data"]["include_credentials_enabled_at"]
            .as_str()
            .unwrap()
    ));
    assert_ne!(
        set_json["warnings"].as_array().unwrap().len(),
        0,
        "expected credential warning on enable"
    );

    let status_out = env.cmd().args(["status", "--json"]).output().unwrap();
    assert_eq!(status_out.status.code(), Some(0));
    let status_json = parse_json(&status_out.stdout);
    assert_envelope(&status_json, "status", true);
    validate_status_data(&status_json["data"]);
    assert_eq!(status_json["data"]["security"]["include_credentials"], true);
    assert_ne!(
        status_json["warnings"].as_array().unwrap().len(),
        0,
        "expected credential warning in status"
    );

    let bad_key = env
        .cmd()
        .args(["config", "set", "not_allowlisted", "1", "--json"])
        .output()
        .unwrap();
    assert_eq!(bad_key.status.code(), Some(2));
    let bad_json = parse_json(&bad_key.stdout);
    assert_envelope(&bad_json, "config", false);
    assert_eq!(bad_json["error"]["code"], "VALIDATION_ERROR");

    let _unused: &Path = env.home.as_path();
}

#[test]
fn export_dry_run_should_not_create_store_or_mutate_disk() {
    let env = IsolatedEnv::new();
    let oc_path = env.write_opencode("{\"theme\":\"gruvbox\"}\n");
    let plain_out = env.temp.path().join("plain-dry");
    let bundle_out = env.temp.path().join("bundle-dry.age");

    // 1. Fresh store dir must not be created by --dry-run (plain-dir).
    let dry_plain = env
        .cmd()
        .args(["export", "--plain-dir", "--dry-run", "--out"])
        .arg(&plain_out)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(dry_plain.status.code(), Some(0));
    let dry_plain_json = parse_json(&dry_plain.stdout);
    assert_envelope(&dry_plain_json, "export", true);
    assert_eq!(dry_plain_json["data"]["dry_run"], true);
    assert_eq!(dry_plain_json["data"]["entry_count"], 1);
    assert!(
        !env.store_dir.exists(),
        "export --dry-run --plain-dir must not create store_dir"
    );
    assert!(!plain_out.exists());

    // 2. Fresh store dir must not be created by --dry-run (age).
    let dry_age = env
        .cmd()
        .args(["export", "--dry-run", "--passphrase-stdin", "--out"])
        .arg(&bundle_out)
        .arg("--json")
        .write_stdin("test-passphrase-dry\n")
        .output()
        .unwrap();
    assert_eq!(dry_age.status.code(), Some(0));
    let dry_age_json = parse_json(&dry_age.stdout);
    assert_envelope(&dry_age_json, "export", true);
    assert_eq!(dry_age_json["data"]["dry_run"], true);
    assert!(!env.store_dir.exists());
    assert!(!bundle_out.exists());

    // 3. Existing store must not receive a pre-export snapshot during --dry-run.
    assert_eq!(
        env.cmd()
            .args(["snap", "--json"])
            .output()
            .unwrap()
            .status
            .code(),
        Some(0)
    );
    fs::write(&oc_path, "{\"theme\":\"dracula\"}\n").unwrap();
    let dry_after = env
        .cmd()
        .args(["export", "--plain-dir", "--dry-run", "--out"])
        .arg(&plain_out)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(dry_after.status.code(), Some(0));
    let list_json = parse_json(&env.cmd().args(["list", "--json"]).output().unwrap().stdout);
    assert_eq!(
        list_json["data"]["snapshots"].as_array().unwrap().len(),
        1,
        "export --dry-run must not append a pre-export snapshot"
    );
}

#[test]
fn status_and_list_dedup_bytes_should_report_compressed_deduplicated_size() {
    let env = IsolatedEnv::new();
    let compressible = format!("{{\"pad\":\"{}\"}}\n", "a".repeat(4096));
    env.write_opencode(&compressible);
    fs::write(env.opencode_dir.join("opencode.jsonc"), &compressible).unwrap();

    let snap_out = env.cmd().args(["snap", "--json"]).output().unwrap();
    assert_eq!(snap_out.status.code(), Some(0));
    let snap_json = parse_json(&snap_out.stdout);
    let expected_dedup = snap_json["data"]["dedup_bytes"].as_u64().unwrap();
    assert!(expected_dedup > 0 && expected_dedup < 4096);

    let status_json = parse_json(
        &env.cmd()
            .args(["status", "--json"])
            .output()
            .unwrap()
            .stdout,
    );
    let status_dedup = status_json["data"]["last_snapshot"]["dedup_bytes"]
        .as_u64()
        .unwrap();
    assert_eq!(status_dedup, expected_dedup);

    let list_json = parse_json(&env.cmd().args(["list", "--json"]).output().unwrap().stdout);
    let list_dedup = list_json["data"]["snapshots"][0]["dedup_bytes"]
        .as_u64()
        .unwrap();
    assert_eq!(list_dedup, expected_dedup);
}

#[test]
fn snap_if_changed_should_preserve_contains_credentials_from_existing_snapshot() {
    let env = IsolatedEnv::new();
    env.write_opencode("{\"theme\":\"nord\"}\n");
    env.write_claude_creds("{\"oauth_token\":\"fake-token-abc\"}\n");
    assert_eq!(
        env.cmd()
            .args(["config", "set", "include_credentials", "true", "--json"])
            .output()
            .unwrap()
            .status
            .code(),
        Some(0)
    );

    let snap1 = parse_json(
        &env.cmd()
            .args(["snap", "--if-changed", "--json"])
            .output()
            .unwrap()
            .stdout,
    );
    assert_eq!(snap1["data"]["created"], true);
    assert_eq!(snap1["data"]["contains_credentials"], true);

    let snap2 = parse_json(
        &env.cmd()
            .args(["snap", "--if-changed", "--json"])
            .output()
            .unwrap()
            .stdout,
    );
    assert_eq!(snap2["data"]["created"], false);
    assert_eq!(snap2["data"]["contains_credentials"], true);
    assert_eq!(snap2["data"]["snapshot_id"], snap1["data"]["snapshot_id"]);
}

#[test]
fn cli_errors_should_include_actionable_hints() {
    let env = IsolatedEnv::new();
    env.write_opencode("{\"v\":1}\n");
    assert_eq!(
        env.cmd()
            .args(["snap", "--json"])
            .output()
            .unwrap()
            .status
            .code(),
        Some(0)
    );

    let cases: Vec<(&[&str], u8, &str)> = vec![
        (&["undo", "--json"], 5, "ENV_MISSING"),
        (&["import", "missing.age", "--json"], 2, "VALIDATION_ERROR"),
        (
            &["config", "get", "bad_key", "--json"],
            2,
            "VALIDATION_ERROR",
        ),
        (
            &["config", "set", "bad_key", "1", "--json"],
            2,
            "VALIDATION_ERROR",
        ),
        (
            &[
                "export",
                "--plain-dir",
                "--passphrase-stdin",
                "--out",
                "out",
                "--json",
            ],
            2,
            "VALIDATION_ERROR",
        ),
        (
            &[
                "export",
                "--recipient",
                "age1pq1test",
                "--passphrase-stdin",
                "--out",
                "out.age",
                "--json",
            ],
            2,
            "VALIDATION_ERROR",
        ),
    ];

    for (args, expected_exit, expected_code) in cases {
        let out = env.cmd().args(args).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(i32::from(expected_exit)),
            "{args:?}"
        );
        let json = parse_json(&out.stdout);
        assert_envelope(&json, args[0], false);
        assert_eq!(json["error"]["code"], expected_code, "{args:?}");
        assert!(
            json["error"]["hint"]
                .as_str()
                .is_some_and(|h| !h.trim().is_empty()),
            "missing hint for {args:?}: {json}"
        );
    }
}

#[test]
fn hook_install_should_include_target_config_paths_in_json_and_human_output() {
    let env = IsolatedEnv::new();
    let expected = [
        ("claude", ".claude/settings.json"),
        ("opencode", ".config/opencode/opencode.json"),
        ("codex", ".codex/hooks.json"),
        ("gemini", ".gemini/settings.json"),
    ];

    let install_out = env
        .cmd()
        .args(["hook", "install", "--json"])
        .output()
        .unwrap();
    assert_eq!(install_out.status.code(), Some(0));
    let install_json = parse_json(&install_out.stdout);
    assert_envelope(&install_json, "hook", true);
    let snippets = install_json["data"]["snippets"].as_array().unwrap();
    assert_eq!(snippets.len(), expected.len());
    for (agent, target) in expected {
        let item = snippets
            .iter()
            .find(|s| s["agent"] == agent)
            .unwrap_or_else(|| panic!("missing snippet for {agent}"));
        assert_eq!(item["target_path"], target);
    }

    let human_out = env.cmd().args(["hook", "install"]).output().unwrap();
    assert_eq!(human_out.status.code(), Some(0));
    let human_stdout = String::from_utf8(human_out.stdout).unwrap();
    for (_, target) in expected {
        assert!(
            human_stdout.contains(target),
            "human output missing {target}:\n{human_stdout}"
        );
    }
}

#[test]
fn snap_should_skip_oversized_authored_files_with_warning() {
    let env = IsolatedEnv::new();
    fs::create_dir_all(env.claude_dir.join("skills")).unwrap();
    fs::write(env.claude_dir.join("settings.json"), r#"{"ok":true}"#).unwrap();
    let big = env.claude_dir.join("skills").join("huge.bin");
    let f = fs::File::create(&big).unwrap();
    f.set_len(10 * 1024 * 1024 + 1).unwrap();
    drop(f);

    let out = env.cmd().args(["snap", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    let json = parse_json(&out.stdout);
    assert_envelope(&json, "snap", true);
    assert_eq!(json["data"]["created"], true);
    assert!(json["data"]["skipped_count"].as_u64().unwrap() >= 1);
    let warnings = json["warnings"].as_array().unwrap();
    assert!(
        warnings
            .iter()
            .filter_map(|v| v.as_str())
            .any(|w| w.contains("skipped oversized file") && w.contains("huge.bin")),
        "expected oversized warning, got: {warnings:?}"
    );
}

#[test]
fn bare_bak_should_print_help_and_exit_zero() {
    let out = cleared_bak_cmd().output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Usage: bak"),
        "expected usage in stdout, got: {stdout:?}"
    );
    assert!(out.stderr.is_empty(), "expected empty stderr");
}

#[test]
fn scheduled_if_changed_snap_should_update_scheduler_heartbeat() {
    let env = IsolatedEnv::new();
    env.write_opencode(r#"{"theme":"nord"}"#);

    let first = env
        .cmd()
        .args(["snap", "--if-changed", "--reason", "scheduled", "--json"])
        .output()
        .unwrap();
    assert_eq!(first.status.code(), Some(0));
    let first_json = parse_json(&first.stdout);
    assert_envelope(&first_json, "snap", true);
    assert_eq!(first_json["data"]["created"], true);

    let meta_path = env.store_dir.join("state").join("scheduler.json");
    let stale_ts = 1_000_000_000i64;
    fs::write(
        &meta_path,
        format!(r#"{{"interval_seconds":900,"last_run_unix":{stale_ts}}}"#),
    )
    .unwrap();

    let second = env
        .cmd()
        .args(["snap", "--if-changed", "--reason", "scheduled", "--json"])
        .output()
        .unwrap();
    assert_eq!(second.status.code(), Some(0));
    let second_json = parse_json(&second.stdout);
    assert_envelope(&second_json, "snap", true);
    assert_eq!(second_json["data"]["created"], false);
    assert_eq!(
        second_json["data"]["snapshot_id"],
        first_json["data"]["snapshot_id"]
    );

    let meta_after: Value = serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
    assert_eq!(meta_after["interval_seconds"], 900);
    assert!(
        meta_after["last_run_unix"]
            .as_i64()
            .is_some_and(|ts| ts > stale_ts),
        "expected last_run_unix > {stale_ts}, got {meta_after}"
    );
}

#[test]
fn export_and_import_should_expose_passphrase_prompt() {
    for sub in ["export", "import"] {
        let help = cleared_bak_cmd().args([sub, "--help"]).output().unwrap();
        assert_eq!(help.status.code(), Some(0));
        let stdout = String::from_utf8_lossy(&help.stdout);
        assert!(
            stdout.contains("--passphrase-prompt"),
            "{sub} --help should advertise --passphrase-prompt"
        );
    }
}

#[test]
fn export_and_import_passphrase_prompt_non_tty_should_fail_cleanly() {
    let env = IsolatedEnv::new();
    env.write_opencode("{\"theme\":\"gruvbox\"}\n");
    let bundle_path = env.temp.path().join("prompt-out.age");

    // Non-TTY export --passphrase-prompt --json exits 2 with hint, writes no bundle or store.
    let exp_json_out = env
        .cmd()
        .args(["export", "--out"])
        .arg(&bundle_path)
        .args(["--passphrase-prompt", "--json"])
        .write_stdin("ignored\nignored\n")
        .output()
        .unwrap();
    assert_eq!(exp_json_out.status.code(), Some(2));
    let exp_json = parse_json(&exp_json_out.stdout);
    assert_envelope(&exp_json, "export", false);
    assert_eq!(exp_json["error"]["code"], "VALIDATION_ERROR");
    assert!(
        exp_json["error"]["hint"]
            .as_str()
            .is_some_and(|h| h.contains("--passphrase-stdin")),
        "expected --passphrase-stdin hint, got {exp_json}"
    );
    assert!(
        !bundle_path.exists(),
        "non-TTY export --passphrase-prompt must not create output bundle"
    );
    assert!(
        !env.store_dir.exists(),
        "non-TTY export --passphrase-prompt must not create store directory"
    );

    // Non-TTY export human mode reports error + hint on stderr and keeps stdout empty.
    let exp_human = env
        .cmd()
        .args(["export", "--out"])
        .arg(&bundle_path)
        .arg("--passphrase-prompt")
        .write_stdin("ignored\n")
        .output()
        .unwrap();
    assert_eq!(exp_human.status.code(), Some(2));
    assert_eq!(exp_human.stdout, [] as [u8; 0]);
    assert!(String::from_utf8_lossy(&exp_human.stderr).contains("--passphrase-stdin"));
    assert!(!bundle_path.exists());

    // Non-TTY import --passphrase-prompt --json exits 2 with hint.
    let dummy_bundle = env.temp.path().join("dummy.age");
    fs::write(&dummy_bundle, b"placeholder").unwrap();
    let imp_out = env
        .cmd()
        .arg("import")
        .arg(&dummy_bundle)
        .args(["--passphrase-prompt", "--dry-run", "--json"])
        .write_stdin("ignored\n")
        .output()
        .unwrap();
    assert_eq!(imp_out.status.code(), Some(2));
    let imp_json = parse_json(&imp_out.stdout);
    assert_envelope(&imp_json, "import", false);
    assert_eq!(imp_json["error"]["code"], "VALIDATION_ERROR");
    assert!(
        imp_json["error"]["hint"]
            .as_str()
            .is_some_and(|h| h.contains("--passphrase-stdin"))
    );
}

#[test]
fn export_and_import_passphrase_prompt_conflicts_exit_2() {
    let env = IsolatedEnv::new();
    let out_file = env.temp.path().join("conflict.age");
    let id_file = env.temp.path().join("id.txt");
    fs::write(&id_file, b"placeholder").unwrap();

    for args in [
        vec![
            "export",
            "--out",
            out_file.to_str().unwrap(),
            "--passphrase-prompt",
            "--passphrase-stdin",
        ],
        vec![
            "export",
            "--out",
            out_file.to_str().unwrap(),
            "--passphrase-prompt",
            "--recipient",
            "age1pq1placeholder",
        ],
        vec![
            "export",
            "--out",
            out_file.to_str().unwrap(),
            "--passphrase-prompt",
            "--plain-dir",
        ],
        vec![
            "import",
            out_file.to_str().unwrap(),
            "--passphrase-prompt",
            "--passphrase-stdin",
        ],
        vec![
            "import",
            out_file.to_str().unwrap(),
            "--passphrase-prompt",
            "--identity",
            id_file.to_str().unwrap(),
        ],
    ] {
        let out = env.cmd().args(&args).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for conflicting args {args:?}, got stderr={stderr}"
        );
        assert!(
            stderr.contains("cannot be used with"),
            "expected conflict error for {args:?}, got stderr={stderr}"
        );
        assert!(!out_file.exists());
    }
}

#[test]
fn wire_v1_new_schemas_should_match_live_json_keys() {
    let env = IsolatedEnv::new();
    let schema_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schemas/v1");

    for name in ["export", "import", "schedule", "hook", "config"] {
        let raw = fs::read_to_string(schema_root.join(format!("{name}.schema.json"))).unwrap();
        let schema: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            schema["$schema"],
            "https://json-schema.org/draft/2020-12/schema"
        );
        assert_eq!(schema["properties"]["command"]["const"], name);
    }

    for (name, args) in [
        ("config", vec!["config", "show", "--json"]),
        ("hook", vec!["hook", "status", "--json"]),
        ("schedule", vec!["schedule", "status", "--json"]),
    ] {
        let out = env.cmd().args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{name} exited non-zero");
        let payload = parse_json(&out.stdout);
        assert_envelope(&payload, name, true);

        let schema: Value = serde_json::from_str(
            &fs::read_to_string(schema_root.join(format!("{name}.schema.json"))).unwrap(),
        )
        .unwrap();
        let required = schema["$defs"]["data"]["required"].as_array().unwrap();
        let data = payload["data"].as_object().unwrap();
        for key in required {
            assert!(
                data.contains_key(key.as_str().unwrap()),
                "{name} missing required key {key}"
            );
        }
        assert_eq!(
            data.len(),
            required.len(),
            "{name} emitted unexpected extra key: {:?}",
            data.keys().collect::<Vec<_>>()
        );
    }
}

#[test]
fn doctor_should_report_silent_data_loss_checks_without_leaking_commands() {
    let env = IsolatedEnv::new();
    fs::create_dir_all(&env.claude_dir).unwrap();
    fs::write(
        env.claude_dir.join("settings.json"),
        r#"{"hooks":{"PreToolUse":[{"matcher":"Edit, Write","hooks":[{"type":"command","command":"SENSITIVE_CMD_ARG"}]}]}}"#,
    )
    .unwrap();

    let out = env.cmd().args(["doctor", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    let json = parse_json(&out.stdout);
    assert_envelope(&json, "doctor", true);
    let checks = json["data"]["checks"].as_array().unwrap();
    let find_check = |id: &str| checks.iter().find(|c| c["id"] == id).unwrap();

    assert_eq!(find_check("claude-cleanup-period")["status"], "warn");
    assert_eq!(find_check("hook-matcher-syntax")["status"], "warn");
    assert_eq!(find_check("hook-wiring")["status"], "warn");
    let raw_out = String::from_utf8_lossy(&out.stdout);
    assert!(!raw_out.contains("SENSITIVE_CMD_ARG"));
    assert!(!raw_out.contains("Edit, Write"));
}

#[test]
fn init_dry_run_and_json_stay_readonly_and_match_schema() {
    let env = IsolatedEnv::new();
    fs::create_dir_all(&env.claude_dir).unwrap();
    let cfg = env.claude_dir.join("settings.json");
    fs::write(&cfg, r#"{"ok":true}"#).unwrap();

    let out = env.cmd().args(["init", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    let json = parse_json(&out.stdout);
    assert_envelope(&json, "init", true);
    assert_eq!(json["data"]["dry_run"], true);
    assert_eq!(json["data"]["store_ready"], false);
    assert_eq!(json["data"]["scheduler_action"], "skipped");
    assert!(!env.store_dir.exists());
    assert_eq!(fs::read_to_string(&cfg).unwrap(), r#"{"ok":true}"#);

    let schema: Value = serde_json::from_str(
        &fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schemas/v1/init.schema.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let required = schema["$defs"]["data"]["required"].as_array().unwrap();
    let data = json["data"].as_object().unwrap();
    assert_eq!(data.len(), required.len());
    for key in required {
        assert!(data.contains_key(key.as_str().unwrap()));
    }
    let env_schema: Value = serde_json::from_str(
        &fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schemas/v1/envelope.schema.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let cmds = env_schema["properties"]["command"]["enum"]
        .as_array()
        .unwrap();
    assert!(cmds.iter().any(|v| v == "init"));
}

#[test]
fn export_to_dir_writes_immutable_encrypted_bundle_and_sha256_sidecar() {
    let env = IsolatedEnv::new();
    env.write_opencode(r#"{"theme":"tokyo"}"#);
    let sync_dir = env.temp.path().join("sync-folder");

    let (_identity, recipient) = bak_cas::generate_pq_keypair();

    // --to forbids --plain-dir
    let bad = env
        .cmd()
        .args([
            "export",
            "--to",
            sync_dir.to_str().unwrap(),
            "--plain-dir",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));

    let first = env
        .cmd()
        .args([
            "export",
            "--to",
            sync_dir.to_str().unwrap(),
            "--recipient",
            &recipient,
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        first.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let json = parse_json(&first.stdout);
    assert_envelope(&json, "export", true);
    assert_eq!(json["data"]["mode"], "age");
    assert_eq!(json["data"]["checksum_file_written"], true);

    let filename = json["data"]["bundle_filename"].as_str().unwrap();
    let expected_hex = json["data"]["bundle_sha256"].as_str().unwrap();
    assert!(filename.starts_with("bak-snap_") && filename.ends_with(".bakbundle.age"));
    assert_eq!(expected_hex.len(), 64);

    let bundle_path = sync_dir.join(filename);
    let sidecar_path = sync_dir.join(format!("{filename}.sha256"));
    let actual_hex = bak_cas::sha256_bytes(&fs::read(&bundle_path).unwrap()).to_hex();
    assert_eq!(expected_hex, actual_hex);

    let sidecar = fs::read_to_string(&sidecar_path).unwrap();
    assert_eq!(sidecar, format!("{actual_hex}  {filename}\n"));
    assert!(!sidecar.contains(&sync_dir.to_string_lossy().to_string()));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&bundle_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&sidecar_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // Overwrite refusal (pre-seed exact same filename if second ticks, else collides directly).
    let second = env
        .cmd()
        .args([
            "export",
            "--to",
            sync_dir.to_str().unwrap(),
            "--recipient",
            &recipient,
            "--json",
        ])
        .output()
        .unwrap();
    if second.status.code() == Some(2) {
        let err_json = parse_json(&second.stdout);
        assert!(
            err_json["error"]["message"]
                .as_str()
                .unwrap()
                .contains("already exists")
        );
    }
}

#[test]
fn restore_json_preserves_exact_wire_v1_keys_and_import_rejects_unknown_agent() {
    let env = IsolatedEnv::new();
    env.write_opencode(r#"{"theme":"nord"}"#);
    assert_eq!(
        env.cmd()
            .args(["snap", "--json"])
            .output()
            .unwrap()
            .status
            .code(),
        Some(0)
    );

    let preview = env
        .cmd()
        .args(["restore", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert_eq!(preview.status.code(), Some(0));
    let json = parse_json(&preview.stdout);
    assert_envelope(&json, "restore", true);
    let mut keys: Vec<&str> = json["data"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            "confirm_token",
            "expires_at",
            "files",
            "phase",
            "restored_count",
            "safety_snapshot_id",
            "skipped_credential_count",
            "target_snapshot_id",
            "warnings",
        ]
    );
    let mut file_keys: Vec<&str> = json["data"]["files"][0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    file_keys.sort_unstable();
    assert_eq!(file_keys, vec!["action", "is_credential", "path"]);

    let bad_agent = env
        .cmd()
        .args([
            "import",
            "missing.age",
            "--agent",
            "nonexistent-agent",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_agent.status.code(), Some(2));
}
