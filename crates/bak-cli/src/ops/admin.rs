//! Doctor, native scheduler, synchronous hook, and read-only config use cases.

use super::status::{
    build_scheduler_doctor_check, build_store_permissions_check, inspect_scheduler_outcome,
};
use super::{
    BrokenSymlinkOutcome, ConfigOutcome, DoctorCheckOutcome, DoctorCheckStatusOutcome,
    DoctorOutcome, HookInfoOutcome, HookSnippetOutcome, MAX_HOOK_STDIN_BYTES,
    OmarchyExclusionsOutcome, ScheduleOutcome, SchedulerBackendOutcome, UseCaseOutput,
    acquire_store_lock, interval_to_seconds, symlink_policy_str,
};
use std::io::{self, Read};

use bak_cas::{SnapshotRequest, create_snapshot};
use bak_core::{
    AppConfig, CanonicalRelPath, ScheduleInterval, ScheduleStatus, Scheduler, SnapshotReason,
    SymlinkPolicy,
};
use bak_os::NativeScheduler;
use serde_json::Value;

use crate::app::{AppContext, SchedulerMeta};
use crate::collect::{
    collect_authored_entries, detect_tracked_agents, match_watched_hook_path,
    scan_symlinks_readonly,
};
use crate::wire::{CliError, ErrorCode, WireCheckStatus, WireSchedulerBackend};

/// Delivery-agnostic schedule action.
#[derive(Debug, Clone)]
pub(crate) enum ScheduleAction {
    /// Install or update the native background timer.
    Install {
        /// Cadence interval.
        interval: ScheduleInterval,
        /// Configured seconds matching `interval`.
        interval_seconds: u64,
        /// Profile slug.
        profile: String,
    },
    /// Remove the native timer.
    Remove {
        /// Profile slug.
        profile: String,
    },
    /// Inspect native timer status.
    Status {
        /// Profile slug.
        profile: String,
    },
}

/// Delivery-agnostic input for `bak schedule`.
#[derive(Debug, Clone)]
pub(crate) struct ScheduleInput {
    /// Action to perform.
    pub(crate) action: ScheduleAction,
}

/// Supported agent identifier for hook snippets/events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HookAgent {
    /// Claude Code.
    Claude,
    /// `OpenCode`.
    Opencode,
    /// Codex.
    Codex,
    /// Gemini CLI.
    Gemini,
}

/// Delivery-agnostic input for `bak hook pre-edit|post-edit`.
#[derive(Debug, Clone)]
pub(crate) struct HookEventInput {
    /// Optional explicit agent override.
    pub(crate) agent: Option<HookAgent>,
    /// Block agent edit if snapshotting fails.
    pub(crate) fail_closed: bool,
}

/// Delivery-agnostic input for `bak hook install|status`.
#[derive(Debug, Clone)]
pub(crate) enum HookInfoInput {
    /// Generate hook JSON snippets.
    Install {
        /// Optional single agent filter.
        agent: Option<HookAgent>,
    },
    /// Report active debounce windows.
    Status,
}

/// Delivery-agnostic action for `bak config`.
#[derive(Debug, Clone)]
pub(crate) enum ConfigAction {
    /// Print all allowlisted config fields.
    Show,
    /// Read one allowlisted config field.
    Get {
        /// Allowlisted key name.
        key: String,
    },
    /// Update one allowlisted config field.
    Set {
        /// Allowlisted key name.
        key: String,
        /// New string value.
        value: String,
    },
}

/// Delivery-agnostic input for `bak config`.
#[derive(Debug, Clone)]
pub(crate) struct ConfigInput {
    /// Config action to execute.
    pub(crate) action: ConfigAction,
}

/// Executes read-only `bak doctor` health, permission, legacy-v1, and symlink checks.
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "doctor runs all read-only health, exclusion, and symlink checks"
)]
pub(crate) fn use_case_doctor(ctx: &AppContext, now_unix: i64) -> UseCaseOutput<DoctorOutcome> {
    let mut checks = Vec::new();
    let mut warnings = Vec::new();

    let (config, config_ok) = match ctx.load_config_readonly() {
        Ok(cfg) => {
            checks.push(DoctorCheckOutcome {
                id: "config-schema".to_owned(),
                status: DoctorCheckStatusOutcome::Pass,
                message: "bak/v2/config.toml validated cleanly in read-only mode".to_owned(),
                hint: None,
            });
            (cfg, true)
        }
        Err(err) => {
            checks.push(DoctorCheckOutcome {
                id: "config-schema".to_owned(),
                status: DoctorCheckStatusOutcome::Fail,
                message: err.message,
                hint: Some("fix bak/v2/config.toml syntax or remove unknown fields".to_owned()),
            });
            (AppConfig::default(), false)
        }
    };

    let mode = ctx.store_mode();
    let store_check =
        build_store_permissions_check(ctx.paths.store_dir.exists(), &mode, &mut warnings);
    checks.push(store_check);

    let sched = inspect_scheduler_outcome(ctx, now_unix, &mut warnings);
    let sched_disabled = warnings
        .iter()
        .any(|w| w == "scheduler is installed but disabled");
    checks.push(build_scheduler_doctor_check(&sched, sched_disabled));

    let detected_agents = detect_tracked_agents(&ctx.paths, &ctx.env_overrides);
    checks.push(DoctorCheckOutcome {
        id: "detected-agents".to_owned(),
        status: DoctorCheckStatusOutcome::Pass,
        message: if detected_agents.is_empty() {
            "no supported agent harness directories detected yet".to_owned()
        } else {
            format!(
                "detected {} agent harness(es): {}",
                detected_agents.len(),
                detected_agents.join(", ")
            )
        },
        hint: None,
    });

    let mut sdl_checks = Vec::new();
    crate::doctor_checks::collect_silent_data_loss_checks(
        ctx,
        &detected_agents,
        &mut sdl_checks,
        &mut warnings,
    );
    checks.extend(sdl_checks.into_iter().map(|c| DoctorCheckOutcome {
        id: c.id,
        status: match c.status {
            WireCheckStatus::Pass => DoctorCheckStatusOutcome::Pass,
            WireCheckStatus::Warn => DoctorCheckStatusOutcome::Warn,
            WireCheckStatus::Fail => DoctorCheckStatusOutcome::Fail,
            WireCheckStatus::Skip => DoctorCheckStatusOutcome::Skip,
        },
        message: c.message,
        hint: c.hint,
    }));

    let enabled_at = AppContext::format_enabled_at_unix(&config, now_unix);
    if config.include_credentials {
        let msg = format!(
            "credentials: INCLUDED (since {})",
            enabled_at.as_deref().unwrap_or("unknown")
        );
        warnings.push(msg.clone());
        checks.push(DoctorCheckOutcome {
            id: "credential-policy".to_owned(),
            status: DoctorCheckStatusOutcome::Warn,
            message: msg,
            hint: Some("exports still require --include-credentials, --confirm-credentials, and age encryption".to_owned()),
        });
    } else {
        checks.push(DoctorCheckOutcome {
            id: "credential-policy".to_owned(),
            status: DoctorCheckStatusOutcome::Pass,
            message: "credentials: excluded (default)".to_owned(),
            hint: None,
        });
    }

    let v1_detected = ctx.paths.v1_legacy_config_hint.exists();
    if v1_detected {
        warnings.push("legacy bak v1 config detected; left untouched".to_owned());
        checks.push(DoctorCheckOutcome {
            id: "legacy-v1-config".to_owned(),
            status: DoctorCheckStatusOutcome::Warn,
            message: "legacy bak v1 config detected and left untouched in read-only mode"
                .to_owned(),
            hint: Some(
                "v2 reads bak/v2/config.toml exclusively and never migrates v1 files".to_owned(),
            ),
        });
    }

    let symlink_report = scan_symlinks_readonly(&ctx.paths, &ctx.env_overrides);
    if !symlink_report.broken_symlinks.is_empty() {
        let msg = format!(
            "{} broken symlink(s) detected",
            symlink_report.broken_symlinks.len()
        );
        warnings.push(msg.clone());
        checks.push(DoctorCheckOutcome {
            id: "broken-symlinks".to_owned(),
            status: DoctorCheckStatusOutcome::Warn,
            message: msg,
            hint: Some(
                "remove or repair the dangling link in the listed harness directory".to_owned(),
            ),
        });
    }

    let omarchy_exclusions = OmarchyExclusionsOutcome {
        detected: symlink_report.omarchy_detected,
        skipped_symlink_count: symlink_report.omarchy_skipped_count,
        account_store_excluded: true,
        rules: vec![
            "/usr/share/omarchy/default/agents/skills/*".to_owned(),
            ".local/state/omarchy/agent-accounts/**".to_owned(),
            ".local/state/omarchy/agents/accounts/**".to_owned(),
            ".config/omarchy/credentials/**".to_owned(),
        ],
    };

    let healthy = config_ok
        && checks
            .iter()
            .all(|check| !matches!(check.status, DoctorCheckStatusOutcome::Fail));

    UseCaseOutput::with_warnings(
        DoctorOutcome {
            healthy,
            checks,
            v1_detected_read_only: v1_detected,
            omarchy_exclusions,
            broken_symlinks: symlink_report
                .broken_symlinks
                .into_iter()
                .map(|s| BrokenSymlinkOutcome {
                    path: s.path,
                    agent: s.agent,
                    reason: s.reason,
                })
                .collect(),
            include_credentials: config.include_credentials,
            include_credentials_enabled_at: enabled_at,
        },
        warnings,
    )
}

/// Executes `bak schedule <install|remove|status>`.
///
/// # Errors
///
/// Returns [`CliError`] on invalid profile slug (`exit 2`) or unavailable scheduler (`exit 5`).
pub(crate) fn use_case_schedule(
    ctx: &AppContext,
    input: &ScheduleInput,
) -> Result<UseCaseOutput<ScheduleOutcome>, CliError> {
    let backend = match ctx.scheduler_backend() {
        WireSchedulerBackend::SystemdUser => SchedulerBackendOutcome::SystemdUser,
        WireSchedulerBackend::Launchd => SchedulerBackendOutcome::Launchd,
        WireSchedulerBackend::TaskScheduler => SchedulerBackendOutcome::TaskScheduler,
        WireSchedulerBackend::None => SchedulerBackendOutcome::None,
    };
    let scheduler = NativeScheduler::for_paths(&ctx.paths);

    match &input.action {
        ScheduleAction::Install {
            interval,
            interval_seconds,
            profile,
        } => {
            let slug = bak_core::ProfileSlug::parse(profile)
                .map_err(|err| CliError::validation(format!("schedule profile: {err}")))?;
            let (sched_interval, interval_secs) = (*interval, *interval_seconds);
            let exe_path = std::env::current_exe().map_err(|err| {
                CliError::env_missing(
                    format!(
                        "schedule install: resolve current executable failed ({:?})",
                        err.kind()
                    ),
                    Some("invoke `bak` from a stable installed path and retry".to_owned()),
                )
            })?;
            let exe_str = exe_path.to_str().ok_or_else(|| {
                CliError::validation("schedule install: executable path is not valid utf-8")
            })?;
            scheduler
                .install(&slug, sched_interval, exe_str)
                .map_err(|err| CliError::from(bak_core::CoreError::Scheduler(err)))?;
            let _ = ctx.write_scheduler_meta(&SchedulerMeta {
                interval_seconds: Some(interval_secs),
                last_run_unix: None,
            });
            Ok(UseCaseOutput::new(ScheduleOutcome {
                action: "install",
                profile: slug.as_str().to_owned(),
                backend,
                installed: true,
                enabled: Some(true),
                interval_seconds: Some(interval_secs),
            }))
        }
        ScheduleAction::Remove { profile } => {
            let slug = bak_core::ProfileSlug::parse(profile)
                .map_err(|err| CliError::validation(format!("schedule profile: {err}")))?;
            scheduler
                .remove(&slug)
                .map_err(|err| CliError::from(bak_core::CoreError::Scheduler(err)))?;
            Ok(UseCaseOutput::new(ScheduleOutcome {
                action: "remove",
                profile: slug.as_str().to_owned(),
                backend,
                installed: false,
                enabled: Some(false),
                interval_seconds: None,
            }))
        }
        ScheduleAction::Status { profile } => {
            let slug = bak_core::ProfileSlug::parse(profile)
                .map_err(|err| CliError::validation(format!("schedule profile: {err}")))?;
            let status = scheduler
                .status(&slug)
                .map_err(|err| CliError::from(bak_core::CoreError::Scheduler(err)))?;
            let meta = ctx.read_scheduler_meta();
            let (installed, enabled, interval_seconds) = match status {
                ScheduleStatus::Installed { enabled, interval } => (
                    true,
                    Some(enabled),
                    interval
                        .map(interval_to_seconds)
                        .or_else(|| meta.and_then(|m| m.interval_seconds)),
                ),
                ScheduleStatus::NotInstalled => (false, Some(false), None),
                ScheduleStatus::Unknown => (false, None, None),
            };
            Ok(UseCaseOutput::new(ScheduleOutcome {
                action: "status",
                profile: slug.as_str().to_owned(),
                backend,
                installed,
                enabled,
                interval_seconds,
            }))
        }
    }
}

/// Executes the ultra-fast synchronous `bak hook pre-edit` / `post-edit` event handler.
///
/// Reads at most 256 KiB from stdin and rejects non-config paths strictly in memory
/// with zero lock acquisition or CAS I/O.
///
/// Returns `(HookDecision, exit_code)`.
#[must_use]
pub(crate) fn use_case_hook_event(
    ctx: &AppContext,
    input: &HookEventInput,
    now_unix: i64,
) -> ((&'static str, Option<String>), u8) {
    let mut raw = Vec::new();
    let cap = (MAX_HOOK_STDIN_BYTES as u64) + 1;
    if io::stdin().lock().take(cap).read_to_end(&mut raw).is_err() {
        return hook_error_response(input.fail_closed, "failed reading hook payload on stdin");
    }
    handle_hook_event_bytes(
        ctx,
        &raw,
        input.agent.map(hook_agent_id),
        input.fail_closed,
        now_unix,
    )
}

pub(crate) fn handle_hook_event_bytes(
    ctx: &AppContext,
    raw: &[u8],
    explicit_agent: Option<&str>,
    fail_closed: bool,
    now_unix: i64,
) -> ((&'static str, Option<String>), u8) {
    if raw.len() > MAX_HOOK_STDIN_BYTES {
        return hook_error_response(fail_closed, "hook stdin payload exceeds 256 KiB cap");
    }
    if raw.is_empty() || raw.iter().all(u8::is_ascii_whitespace) {
        return (allow_decision(), 0);
    }

    let candidates = extract_hook_candidates(raw);
    let matched = candidates.iter().find_map(|candidate| {
        match_watched_hook_path(&ctx.paths, &ctx.env_overrides, candidate)
            .map(|agent| (agent, candidate.as_str()))
    });
    let Some((agent, matched_path)) = matched else {
        return (allow_decision(), 0);
    };

    let target_agent = explicit_agent.unwrap_or(agent);
    if let Err(err) = try_hook_snapshot(ctx, target_agent, matched_path, now_unix) {
        if matches!(err.code, ErrorCode::LockBusy) {
            tracing::warn!("bak hook skipped snapshot because store lock is busy");
            return (allow_decision(), 0);
        }
        return hook_error_response(fail_closed, &err.message);
    }

    (allow_decision(), 0)
}

/// Executes `bak hook install` or `bak hook status`.
///
/// # Errors
///
/// Returns [`CliError`] if config loading fails.
pub(crate) fn use_case_hook_info(
    ctx: &AppContext,
    input: &HookInfoInput,
) -> Result<UseCaseOutput<HookInfoOutcome>, CliError> {
    let config = ctx.load_config_readonly()?;
    match input {
        HookInfoInput::Install { agent } => {
            let agents: &[HookAgent] = match agent {
                Some(single) => std::slice::from_ref(single),
                None => &[
                    HookAgent::Claude,
                    HookAgent::Opencode,
                    HookAgent::Codex,
                    HookAgent::Gemini,
                ],
            };
            let snippets = agents.iter().copied().map(build_hook_snippet).collect();
            Ok(UseCaseOutput::new(HookInfoOutcome {
                action: "install",
                debounce_seconds: config.debounce_seconds,
                volatile_debounce_seconds: config.volatile_debounce_seconds,
                snippets,
            }))
        }
        HookInfoInput::Status => Ok(UseCaseOutput::new(HookInfoOutcome {
            action: "status",
            debounce_seconds: config.debounce_seconds,
            volatile_debounce_seconds: config.volatile_debounce_seconds,
            snippets: Vec::new(),
        })),
    }
}

/// Executes `bak config <show|get|set>`.
///
/// # Errors
///
/// Returns [`CliError`] on unknown key, invalid value (`exit 2`), or config write failure.
pub(crate) fn use_case_config(
    ctx: &AppContext,
    input: &ConfigInput,
    now_unix: i64,
) -> Result<UseCaseOutput<ConfigOutcome>, CliError> {
    let mut config = ctx.load_config_readonly()?;
    match &input.action {
        ConfigAction::Show => {
            let warnings = AppContext::credential_warning_at(&config, now_unix)
                .into_iter()
                .collect();
            Ok(UseCaseOutput::with_warnings(
                config_to_outcome("show", &config, None, None, now_unix),
                warnings,
            ))
        }
        ConfigAction::Get { key } => {
            let value = get_config_value(&config, key)?;
            Ok(UseCaseOutput::new(config_to_outcome(
                "get",
                &config,
                Some(key.clone()),
                Some(value),
                now_unix,
            )))
        }
        ConfigAction::Set { key, value } => {
            apply_config_set(&mut config, key, value, now_unix)?;
            ctx.save_config(&config)?;
            let warnings = if key == "include_credentials" && config.include_credentials {
                AppContext::credential_warning_at(&config, now_unix)
                    .into_iter()
                    .collect()
            } else {
                Vec::new()
            };
            let normalized = get_config_value(&config, key)?;
            Ok(UseCaseOutput::with_warnings(
                config_to_outcome(
                    "set",
                    &config,
                    Some(key.clone()),
                    Some(normalized),
                    now_unix,
                ),
                warnings,
            ))
        }
    }
}

fn try_hook_snapshot(
    ctx: &AppContext,
    _agent: &str,
    matched_path: &str,
    now_unix: i64,
) -> Result<(), CliError> {
    let config = ctx.load_config_readonly()?;
    let store = ctx.ensure_store()?;
    let _lock = acquire_store_lock(&store, ctx.fs)?;
    let debounce_state = store.read_debounce_state(&ctx.fs)?;
    let is_claude_state = matched_path.replace('\\', "/").ends_with(".claude.json");
    if is_claude_state {
        let rel = CanonicalRelPath::parse(".claude.json")
            .map_err(|err| CliError::validation(format!("hook path: {err}")))?;
        let last = debounce_state.get(rel.case_fold_key().as_str()).copied();
        if bak_cas::check_debounce(&rel, last, now_unix, &config).is_debounced() {
            return Ok(());
        }
    }
    // Capture a full baseline across all tracked harnesses so `bak status` never sees partial drift.
    let collected = collect_authored_entries(ctx, &config, None)?;
    if collected.entries.is_empty() {
        return Ok(());
    }
    let inputs = collected
        .entries
        .into_iter()
        .map(crate::collect::CollectedEntry::into_snapshot_input)
        .collect();
    let _ = create_snapshot(
        &store,
        &ctx.fs,
        SnapshotRequest {
            reason: SnapshotReason::Hook,
            label: None,
            now_unix,
            if_changed: true,
            config: &config,
            entries: inputs,
        },
    )?;
    Ok(())
}

pub(crate) fn extract_hook_candidates(raw: &[u8]) -> Vec<String> {
    let Ok(json): Result<Value, _> = serde_json::from_slice(raw) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for ptr in ["/tool_input/file_path", "/tool_input/path", "/path"] {
        if let Some(s) = json.pointer(ptr).and_then(Value::as_str) {
            out.push(s.to_owned());
        }
    }
    if let Some(arr) = json.pointer("/tool_input/paths").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                out.push(s.to_owned());
            }
        }
    }
    for ptr in ["/tool_input/command", "/command"] {
        if let Some(cmd) = json.pointer(ptr).and_then(Value::as_str) {
            for token in
                cmd.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '=' | ';'))
            {
                if !token.is_empty() {
                    out.push(token.to_owned());
                }
            }
        }
    }
    out
}

const fn allow_decision() -> (&'static str, Option<String>) {
    ("allow", None)
}

fn hook_error_response(fail_closed: bool, message: &str) -> ((&'static str, Option<String>), u8) {
    if fail_closed {
        (
            (
                "block",
                Some(format!("bak pre-edit snapshot failed: {message}")),
            ),
            2,
        )
    } else {
        tracing::warn!("bak hook snapshot skipped after error: {message}");
        (allow_decision(), 0)
    }
}

pub(crate) fn build_hook_snippet(agent: HookAgent) -> HookSnippetOutcome {
    let id = hook_agent_id(agent);
    let (target_path, snippet) = match agent {
        HookAgent::Claude => (
            ".claude/settings.json",
            r#"{"hooks":{"PreToolUse":[{"matcher":"Write|Edit|MultiEdit|Bash","hooks":[{"type":"command","command":"bak hook pre-edit --agent claude"}]}]}}"#
                .to_owned(),
        ),
        HookAgent::Opencode => (
            ".config/opencode/opencode.json",
            r#"{"plugin":"bak-hook","event":"tool.execute.before","command":"bak hook pre-edit --agent opencode"}"#
                .to_owned(),
        ),
        HookAgent::Codex => (
            ".codex/hooks.json",
            r#"{"hooks":{"PreToolUse":[{"matcher":"apply_patch|shell","hooks":[{"type":"command","command":"bak hook pre-edit --agent codex"}]}]}}"#
                .to_owned(),
        ),
        HookAgent::Gemini => (
            ".gemini/settings.json",
            r#"{"hooks":{"BeforeTool":[{"matcher":"write_file|replace|run_shell_command","hooks":[{"type":"command","command":"bak hook pre-edit --agent gemini"}]}]}}"#
                .to_owned(),
        ),
    };
    HookSnippetOutcome {
        agent: id,
        target_path,
        snippet,
    }
}

const fn hook_agent_id(agent: HookAgent) -> &'static str {
    match agent {
        HookAgent::Claude => "claude",
        HookAgent::Opencode => "opencode",
        HookAgent::Codex => "codex",
        HookAgent::Gemini => "gemini",
    }
}

fn get_config_value(config: &AppConfig, key: &str) -> Result<String, CliError> {
    match key {
        "include_credentials" => Ok(config.include_credentials.to_string()),
        "debounce_seconds" => Ok(config.debounce_seconds.to_string()),
        "volatile_debounce_seconds" => Ok(config.volatile_debounce_seconds.to_string()),
        "symlink_policy" => Ok(symlink_policy_str(config.symlink_policy).to_owned()),
        _ => Err(CliError::validation_with_hint(
            format!("config: unknown or non-allowlisted key '{key}'"),
            "valid keys: include_credentials, debounce_seconds, volatile_debounce_seconds, symlink_policy",
        )),
    }
}

fn apply_config_set(
    config: &mut AppConfig,
    key: &str,
    value: &str,
    now_unix: i64,
) -> Result<(), CliError> {
    match key {
        "include_credentials" => {
            let enabled = match value {
                "true" => true,
                "false" => false,
                _ => {
                    return Err(CliError::validation_with_hint(
                        "config set include_credentials: expected 'true' or 'false'",
                        "use `bak config set include_credentials true` or `false`",
                    ));
                }
            };
            config.include_credentials = enabled;
            config.include_credentials_enabled_at = enabled.then_some(now_unix);
        }
        "debounce_seconds" => {
            let secs = value.parse::<u64>().map_err(|_| {
                CliError::validation_with_hint(
                    "config set debounce_seconds: expected integer seconds",
                    "pass a non-negative integer number of seconds",
                )
            })?;
            config.debounce_seconds = secs;
        }
        "volatile_debounce_seconds" => {
            let secs = value.parse::<u64>().map_err(|_| {
                CliError::validation_with_hint(
                    "config set volatile_debounce_seconds: expected integer seconds",
                    "pass a non-negative integer number of seconds",
                )
            })?;
            config.volatile_debounce_seconds = secs;
        }
        "symlink_policy" => {
            config.symlink_policy = match value {
                "platform-default" => SymlinkPolicy::PlatformDefault,
                "preserve-relative" => SymlinkPolicy::PreserveRelative,
                "copy-content" => SymlinkPolicy::CopyContent,
                "skip" => SymlinkPolicy::Skip,
                _ => {
                    return Err(CliError::validation_with_hint(
                        "config set symlink_policy: expected platform-default, preserve-relative, copy-content, or skip",
                        "valid values: platform-default, preserve-relative, copy-content, skip",
                    ));
                }
            };
        }
        _ => {
            return Err(CliError::validation_with_hint(
                format!("config set: unknown or non-allowlisted key '{key}'"),
                "valid keys: include_credentials, debounce_seconds, volatile_debounce_seconds, symlink_policy",
            ));
        }
    }
    config
        .validate()
        .map_err(|err| CliError::from(bak_core::CoreError::Config(err)))
}

fn config_to_outcome(
    action: &'static str,
    config: &AppConfig,
    key: Option<String>,
    value: Option<String>,
    now_unix: i64,
) -> ConfigOutcome {
    ConfigOutcome {
        action,
        include_credentials: config.include_credentials,
        include_credentials_enabled_at: AppContext::format_enabled_at_unix(config, now_unix),
        debounce_seconds: config.debounce_seconds,
        volatile_debounce_seconds: config.volatile_debounce_seconds,
        symlink_policy: symlink_policy_str(config.symlink_policy).to_owned(),
        key,
        value,
    }
}
