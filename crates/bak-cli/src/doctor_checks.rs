//! Read-only silent-data-loss checks for `bak doctor`.
//!
//! All checks inspect only non-secret config keys (`cleanupPeriodDays`, hook
//! `matcher` syntax, and boolean presence of `bak hook pre-edit`) with a strict
//! 1 MiB cap and zero symlink dereferencing. Raw command strings, extra keys,
//! and malformed file contents are never echoed.

use bak_core::{CanonicalRelPath, EntryKind, SafeFs};
use serde_json::Value;

use crate::app::AppContext;
use crate::collect::mapped_roots;
use crate::wire::{DoctorCheckWire, WireCheckStatus};

const MAX_DOCTOR_CONFIG_BYTES: u64 = 1024 * 1024;
const HOOK_NEEDLE: &str = "bak hook pre-edit";
const CLAUDE_CLEANUP_MIN_SAFE_DAYS: u64 = 30;

/// Appends silent-data-loss health checks for all `detected_agents`.
pub(crate) fn collect_silent_data_loss_checks(
    ctx: &AppContext,
    detected_agents: &[String],
    checks: &mut Vec<DoctorCheckWire>,
    warnings: &mut Vec<String>,
) {
    let has_agent = |id: &str| detected_agents.iter().any(|a| a == id);

    let claude_json = if has_agent("claude") {
        let parsed = read_agent_json_config_bounded(ctx, "claude", "settings.json");
        let check = check_claude_cleanup_period(parsed.as_ref());
        if check.status == WireCheckStatus::Warn {
            warnings.push(check.message.clone());
        }
        checks.push(check);
        parsed
    } else {
        None
    };

    let codex_hooks = if has_agent("codex") {
        read_agent_json_config_bounded(ctx, "codex", "hooks.json")
    } else {
        None
    };
    let gemini_json = if has_agent("gemini") {
        read_agent_json_config_bounded(ctx, "gemini", "settings.json")
    } else {
        None
    };
    let opencode_json = if has_agent("opencode") {
        read_agent_json_config_bounded(ctx, "opencode", "opencode.json")
    } else {
        None
    };

    let matcher_targets = [
        has_agent("claude").then_some(("claude", claude_json.as_ref())),
        has_agent("codex").then_some(("codex", codex_hooks.as_ref())),
        has_agent("gemini").then_some(("gemini", gemini_json.as_ref())),
    ];
    if let Some(check) = check_hook_matcher_syntax(&matcher_targets) {
        if check.status == WireCheckStatus::Warn {
            warnings.push(check.message.clone());
        }
        checks.push(check);
    }

    let wiring_targets = [
        has_agent("claude").then_some(("claude", claude_json.as_ref())),
        has_agent("opencode").then_some(("opencode", opencode_json.as_ref())),
        has_agent("codex").then_some(("codex", codex_hooks.as_ref())),
        has_agent("gemini").then_some(("gemini", gemini_json.as_ref())),
    ];
    if let Some(check) = check_hook_wiring(&wiring_targets) {
        if check.status == WireCheckStatus::Warn {
            warnings.push(check.message.clone());
        }
        checks.push(check);
    }
}

fn read_agent_json_config_bounded(ctx: &AppContext, agent: &str, file_name: &str) -> Option<Value> {
    for mapped in mapped_roots(&ctx.paths, &ctx.env_overrides) {
        if mapped.agent != agent || !mapped.fs_root.exists() {
            continue;
        }
        let rel_str = if mapped.rel_base.is_empty() {
            file_name.to_owned()
        } else {
            format!("{}/{file_name}", mapped.rel_base)
        };
        let Ok(rel) = CanonicalRelPath::parse(&rel_str) else {
            continue;
        };
        let Ok(root) = AppContext::verify_existing_dir(&mapped.fs_root) else {
            continue;
        };
        let Ok(meta) = ctx.fs.metadata(&root, &rel) else {
            continue;
        };
        if meta.kind != EntryKind::Regular || meta.size > MAX_DOCTOR_CONFIG_BYTES {
            return None;
        }
        let bytes = ctx
            .fs
            .read_file_bounded(&root, &rel, MAX_DOCTOR_CONFIG_BYTES)
            .ok()?;
        return serde_json::from_slice(&bytes).ok();
    }
    None
}

fn check_claude_cleanup_period(settings: Option<&Value>) -> DoctorCheckWire {
    let days = settings
        .and_then(Value::as_object)
        .and_then(|obj| obj.get("cleanupPeriodDays"))
        .and_then(Value::as_u64);

    match days {
        Some(val) if val > CLAUDE_CLEANUP_MIN_SAFE_DAYS => DoctorCheckWire {
            id: "claude-cleanup-period".to_owned(),
            status: WireCheckStatus::Pass,
            message: format!("claude cleanupPeriodDays is {val} (> {CLAUDE_CLEANUP_MIN_SAFE_DAYS})"),
            hint: None,
        },
        Some(val) => DoctorCheckWire {
            id: "claude-cleanup-period".to_owned(),
            status: WireCheckStatus::Warn,
            message: format!(
                "claude cleanupPeriodDays is {val} (<= {CLAUDE_CLEANUP_MIN_SAFE_DAYS}; transcripts may be pruned early)"
            ),
            hint: Some(
                "set cleanupPeriodDays > 30 in ~/.claude/settings.json if you rely on Claude Code transcript retention"
                    .to_owned(),
            ),
        },
        None => DoctorCheckWire {
            id: "claude-cleanup-period".to_owned(),
            status: WireCheckStatus::Warn,
            message: format!(
                "claude cleanupPeriodDays is unset (defaults to {CLAUDE_CLEANUP_MIN_SAFE_DAYS} days)"
            ),
            hint: Some(
                "set cleanupPeriodDays > 30 in ~/.claude/settings.json if you rely on Claude Code transcript retention"
                    .to_owned(),
            ),
        },
    }
}

fn check_hook_matcher_syntax(
    targets: &[Option<(&str, Option<&Value>)>; 3],
) -> Option<DoctorCheckWire> {
    if targets.iter().all(Option::is_none) {
        return None;
    }
    let mut bad = Vec::new();
    for entry in targets.iter().flatten() {
        let (agent, Some(json)) = *entry else {
            continue;
        };
        let events: &[&str] = match agent {
            "claude" => &["PreToolUse", "PostToolUse"],
            "codex" => &["PreToolUse"],
            "gemini" => &["BeforeTool"],
            _ => &[],
        };
        for event in events {
            if has_comma_matcher(json, event) {
                bad.push(format!("{agent}:{event}"));
            }
        }
    }

    if bad.is_empty() {
        Some(DoctorCheckWire {
            id: "hook-matcher-syntax".to_owned(),
            status: WireCheckStatus::Pass,
            message: "no comma-joined hook matchers detected".to_owned(),
            hint: None,
        })
    } else {
        Some(DoctorCheckWire {
            id: "hook-matcher-syntax".to_owned(),
            status: WireCheckStatus::Warn,
            message: format!(
                "comma-joined hook matcher(s) detected in {} (use '|' instead of ',')",
                bad.join(", ")
            ),
            hint: Some(
                "replace comma-separated hook matchers with regex alternation such as 'Write|Edit'"
                    .to_owned(),
            ),
        })
    }
}

fn has_comma_matcher(json: &Value, event: &str) -> bool {
    json.get("hooks")
        .and_then(|h| h.get(event))
        .and_then(Value::as_array)
        .is_some_and(|entries| {
            entries.iter().any(|entry| {
                entry
                    .get("matcher")
                    .and_then(Value::as_str)
                    .is_some_and(|m| m.contains(','))
            })
        })
}

fn check_hook_wiring(targets: &[Option<(&str, Option<&Value>)>; 4]) -> Option<DoctorCheckWire> {
    if targets.iter().all(Option::is_none) {
        return None;
    }
    let mut missing = Vec::new();
    for entry in targets.iter().flatten() {
        let (agent, json_opt) = *entry;
        let wired = json_opt.is_some_and(|json| is_agent_hook_wired(agent, json));
        if !wired {
            missing.push(agent);
        }
    }

    if missing.is_empty() {
        Some(DoctorCheckWire {
            id: "hook-wiring".to_owned(),
            status: WireCheckStatus::Pass,
            message: "bak hook pre-edit wiring detected for all detected hook agent(s)".to_owned(),
            hint: None,
        })
    } else {
        Some(DoctorCheckWire {
            id: "hook-wiring".to_owned(),
            status: WireCheckStatus::Warn,
            message: format!(
                "missing bak hook pre-edit wiring for: {}",
                missing.join(", ")
            ),
            hint: Some("run `bak hook install --agent <id>` or `bak init`".to_owned()),
        })
    }
}

fn is_agent_hook_wired(agent: &str, json: &Value) -> bool {
    match agent {
        "claude" | "codex" => event_has_hook_command(json, "PreToolUse"),
        "gemini" => event_has_hook_command(json, "BeforeTool"),
        "opencode" => {
            let matches_event = json
                .get("event")
                .and_then(Value::as_str)
                .is_some_and(|ev| ev == "tool.execute.before");
            let matches_cmd = json
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(|cmd| cmd.contains(HOOK_NEEDLE));
            matches_event && matches_cmd
        }
        _ => false,
    }
}

fn event_has_hook_command(json: &Value, event: &str) -> bool {
    json.get("hooks")
        .and_then(|h| h.get(event))
        .and_then(Value::as_array)
        .is_some_and(|entries| {
            entries.iter().any(|entry| {
                entry
                    .get("hooks")
                    .and_then(Value::as_array)
                    .is_some_and(|hooks| {
                        hooks.iter().any(|hook| {
                            let valid_type = hook
                                .get("type")
                                .and_then(Value::as_str)
                                .is_none_or(|t| t == "command");
                            valid_type
                                && hook
                                    .get("command")
                                    .and_then(Value::as_str)
                                    .is_some_and(|cmd| cmd.contains(HOOK_NEEDLE))
                        })
                    })
            })
        })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use bak_os::{EnvPaths, OsFs};
    use tempfile::TempDir;

    use super::*;

    fn test_ctx(temp: &TempDir) -> AppContext {
        let root = temp.path();
        let home_dir = root.join("home");
        let config_root = root.join("config");
        let data_root = root.join("data");
        let state_root = root.join("state");
        fs::create_dir_all(&home_dir).unwrap();
        fs::create_dir_all(&config_root).unwrap();
        fs::create_dir_all(&data_root).unwrap();
        fs::create_dir_all(&state_root).unwrap();
        AppContext {
            paths: EnvPaths {
                platform: bak_core::OsPlatform::Linux,
                config_file: config_root.join("bak/v2/config.toml"),
                store_dir: data_root.join("bak/v2/store"),
                state_dir: state_root.join("bak/v2"),
                v1_legacy_config_hint: config_root.join("bak/config.json"),
                home_dir,
                config_root,
                data_root,
                state_root,
            },
            env_overrides: Vec::new(),
            fs: OsFs::new(),
        }
    }

    #[test]
    fn claude_cleanup_period_warns_when_unset_or_low_and_passes_above_30() {
        let unset = check_claude_cleanup_period(None);
        assert_eq!(unset.status, WireCheckStatus::Warn);
        assert!(unset.message.contains("unset"));

        let low_val: Value = serde_json::json!({"cleanupPeriodDays": 30, "secret": "never-echo"});
        let low = check_claude_cleanup_period(Some(&low_val));
        assert_eq!(low.status, WireCheckStatus::Warn);
        assert!(low.message.contains("30"));
        assert!(!low.message.contains("never-echo"));

        let high_val: Value = serde_json::json!({"cleanupPeriodDays": 90});
        let high = check_claude_cleanup_period(Some(&high_val));
        assert_eq!(high.status, WireCheckStatus::Pass);
        assert!(high.message.contains("90"));
    }

    #[test]
    fn silent_data_loss_checks_detect_comma_matcher_and_missing_hook_without_leaking_commands() {
        let temp = TempDir::new().unwrap();
        let ctx = test_ctx(&temp);
        let claude = ctx.paths.home_dir.join(".claude");
        let codex = ctx.paths.home_dir.join(".codex");
        fs::create_dir_all(&claude).unwrap();
        fs::create_dir_all(&codex).unwrap();

        fs::write(
            claude.join("settings.json"),
            r#"{"cleanupPeriodDays":60,"hooks":{"PreToolUse":[{"matcher":"Edit, Write","hooks":[{"type":"command","command":"SECRET_CMD_TOKEN=xyz bak hook pre-edit --agent claude"}]}]}}"#,
        )
        .unwrap();
        fs::write(
            codex.join("hooks.json"),
            r#"{"hooks":{"PreToolUse":[{"matcher":"apply_patch|shell","hooks":[{"type":"command","command":"other-tool"}]}]}}"#,
        )
        .unwrap();

        let mut checks = Vec::new();
        let mut warnings = Vec::new();
        collect_silent_data_loss_checks(
            &ctx,
            &["claude".to_owned(), "codex".to_owned()],
            &mut checks,
            &mut warnings,
        );

        let cleanup = checks
            .iter()
            .find(|c| c.id == "claude-cleanup-period")
            .unwrap();
        assert_eq!(cleanup.status, WireCheckStatus::Pass);

        let matcher = checks
            .iter()
            .find(|c| c.id == "hook-matcher-syntax")
            .unwrap();
        assert_eq!(matcher.status, WireCheckStatus::Warn);
        assert!(matcher.message.contains("claude:PreToolUse"));
        assert!(!matcher.message.contains("Edit, Write"));
        assert!(!matcher.message.contains("SECRET_CMD_TOKEN"));

        let wiring = checks.iter().find(|c| c.id == "hook-wiring").unwrap();
        assert_eq!(wiring.status, WireCheckStatus::Warn);
        assert!(wiring.message.contains("codex"));
        assert!(!wiring.message.contains("claude"));
        assert!(!wiring.message.contains("other-tool"));
    }

    #[test]
    fn read_json_config_bounded_should_ignore_oversized_and_symlinks() {
        let temp = TempDir::new().unwrap();
        let ctx = test_ctx(&temp);
        let claude = ctx.paths.home_dir.join(".claude");
        fs::create_dir_all(&claude).unwrap();

        let big = format!(
            r#"{{"cleanupPeriodDays":90,"pad":"{}"}}"#,
            "a".repeat(usize::try_from(MAX_DOCTOR_CONFIG_BYTES).unwrap() + 16)
        );
        fs::write(claude.join("settings.json"), big).unwrap();
        assert!(read_agent_json_config_bounded(&ctx, "claude", "settings.json").is_none());

        #[cfg(unix)]
        {
            let target = temp.path().join("outside.json");
            fs::write(&target, r#"{"cleanupPeriodDays":90}"#).unwrap();
            fs::remove_file(claude.join("settings.json")).unwrap();
            std::os::unix::fs::symlink(&target, claude.join("settings.json")).unwrap();
            assert!(read_agent_json_config_bounded(&ctx, "claude", "settings.json").is_none());
        }
    }

    #[test]
    fn hook_wiring_should_ignore_env_strings_and_respect_agent_overrides() {
        let temp = TempDir::new().unwrap();
        let mut ctx = test_ctx(&temp);
        let custom_claude = ctx.paths.home_dir.join("custom-claude");
        fs::create_dir_all(&custom_claude).unwrap();
        ctx.env_overrides = vec![(
            "CLAUDE_CONFIG_DIR".to_owned(),
            custom_claude.to_string_lossy().into_owned(),
        )];
        fs::write(
            custom_claude.join("settings.json"),
            r#"{"cleanupPeriodDays":45,"env":{"BAK_PRE_EDIT_COMMAND":"bak hook pre-edit --agent claude"}}"#,
        )
        .unwrap();

        let mut checks = Vec::new();
        let mut warnings = Vec::new();
        collect_silent_data_loss_checks(&ctx, &["claude".to_owned()], &mut checks, &mut warnings);

        let cleanup = checks
            .iter()
            .find(|c| c.id == "claude-cleanup-period")
            .unwrap();
        assert_eq!(cleanup.status, WireCheckStatus::Pass);

        let wiring = checks.iter().find(|c| c.id == "hook-wiring").unwrap();
        assert_eq!(wiring.status, WireCheckStatus::Warn);
        assert!(wiring.message.contains("claude"));
    }
}
