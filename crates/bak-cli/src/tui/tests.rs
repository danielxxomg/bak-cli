use std::fs;

use bak_core::{OsPlatform, SnapshotReason};
use bak_os::{EnvPaths, OsFs};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tempfile::TempDir;
use zeroize::Zeroizing;

use super::app::{Action, AppState, Effect, KeyInput, View, update};
use super::render::render;
use crate::app::AppContext;
use crate::ops::{
    BrokenSymlinkOutcome, DiffOutcome, DiffStatusOutcome, DoctorCheckOutcome,
    DoctorCheckStatusOutcome, DoctorOutcome, FileDiffOutcome, OmarchyExclusionsOutcome,
    RestoreActionOutcome, RestoreFileOutcome, RestoreOutcome, RestorePhaseOutcome,
    SchedulerBackendOutcome, SchedulerStatusOutcome, SecurityStatusOutcome, SnapshotSummaryOutcome,
    StatusOutcome, StatusStateOutcome,
};
use crate::wire::CLI_REDACTED_MARKER;

fn sample_snapshot(id: &str, label: Option<&str>, creds: bool) -> SnapshotSummaryOutcome {
    SnapshotSummaryOutcome {
        id: id.to_owned(),
        created_at: "2026-12-26T12:00:00Z".to_owned(),
        reason: SnapshotReason::Manual,
        label: label.map(str::to_owned),
        agents: vec!["claude".to_owned(), "opencode".to_owned()],
        file_count: 3,
        dedup_bytes: 2048,
        contains_credentials: creds,
        contains_rotating_auth: false,
    }
}

fn sample_status(state: StatusStateOutcome, include_credentials: bool) -> StatusOutcome {
    StatusOutcome {
        state,
        tracked_agents: vec!["claude".to_owned(), "opencode".to_owned()],
        drifted_count: u64::from(state == StatusStateOutcome::Drifted),
        last_snapshot: None,
        scheduler: SchedulerStatusOutcome {
            installed: true,
            backend: SchedulerBackendOutcome::SystemdUser,
            interval_seconds: Some(900),
            last_run_at: Some("2026-12-26T12:00:00Z".to_owned()),
            stale: false,
        },
        security: SecurityStatusOutcome {
            include_credentials,
            include_credentials_enabled_at: include_credentials
                .then(|| "2026-12-26T10:00:00Z".to_owned()),
            store_mode: "0700".to_owned(),
        },
    }
}

fn sample_doctor() -> DoctorOutcome {
    DoctorOutcome {
        healthy: false,
        checks: vec![
            DoctorCheckOutcome {
                id: "claude-cleanup-period".to_owned(),
                status: DoctorCheckStatusOutcome::Warn,
                message: "claude cleanupPeriodDays is 30 (<= 30)".to_owned(),
                hint: Some("set cleanupPeriodDays > 30".to_owned()),
            },
            DoctorCheckOutcome {
                id: "hook-matcher-syntax".to_owned(),
                status: DoctorCheckStatusOutcome::Pass,
                message: "no comma-joined hook matchers detected".to_owned(),
                hint: None,
            },
            DoctorCheckOutcome {
                id: "hook-wiring".to_owned(),
                status: DoctorCheckStatusOutcome::Warn,
                message: "missing bak hook pre-edit wiring for: opencode".to_owned(),
                hint: Some("run `bak hook install --agent opencode`".to_owned()),
            },
        ],
        v1_detected_read_only: true,
        omarchy_exclusions: OmarchyExclusionsOutcome {
            detected: true,
            skipped_symlink_count: 4,
            account_store_excluded: true,
            rules: vec!["/usr/share/omarchy/default/agents/skills/*".to_owned()],
        },
        broken_symlinks: vec![BrokenSymlinkOutcome {
            path: "claude/skills/broken".to_owned(),
            agent: Some("claude".to_owned()),
            reason: "dangling relative symlink".to_owned(),
        }],
        include_credentials: false,
        include_credentials_enabled_at: None,
    }
}

fn sample_diff_with_redacted() -> DiffOutcome {
    DiffOutcome {
        from: Some("snap-001".to_owned()),
        to: "live".to_owned(),
        stat_only: false,
        max_lines: 200,
        truncated: false,
        files: vec![
            FileDiffOutcome {
                path: "opencode/opencode.json".to_owned(),
                agent: Some("opencode".to_owned()),
                status: DiffStatusOutcome::Modified,
                binary: false,
                redacted: false,
                size_bytes: Some(42),
                sha256_prefix: Some("abcd1234".to_owned()),
                hunk: Some(
                    "@@ -1,2 +1,2 @@\n-{\"theme\":\"old\"}\n+{\"theme\":\"nord\"}\n".to_owned(),
                ),
                lines_added: 1,
                lines_removed: 1,
            },
            FileDiffOutcome {
                path: "claude/.credentials.json".to_owned(),
                agent: Some("claude".to_owned()),
                status: DiffStatusOutcome::SkippedCredential,
                binary: false,
                redacted: true,
                size_bytes: None,
                sha256_prefix: None,
                // Belt-and-suspenders test: renderer must never emit hunk bytes if `redacted` is true.
                hunk: Some("SUPER_SECRET_RAW_TOKEN_VALUE".to_owned()),
                lines_added: 0,
                lines_removed: 0,
            },
        ],
    }
}

fn render_to_string(state: &AppState, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|frame| render(frame, state)).unwrap();
    let buffer = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..height {
        for x in 0..width {
            out.push_str(buffer[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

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
            platform: OsPlatform::Linux,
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
fn timeline_navigation_clamps_bounds_and_opens_diff_or_restore_preview() {
    let state = AppState::new();
    let (state, effect) = update(
        state,
        Action::DataLoaded {
            status: sample_status(StatusStateOutcome::Drifted, false),
            snapshots: vec![
                sample_snapshot("snap-002", Some("latest"), false),
                sample_snapshot("snap-001", Some("initial"), true),
            ],
            doctor: sample_doctor(),
        },
    );
    assert_eq!(effect, Effect::None);
    assert_eq!(state.selected, 0);

    let (state, _) = update(state, Action::Key(KeyInput::Up));
    assert_eq!(state.selected, 0);

    let (state, _) = update(state, Action::Key(KeyInput::Down));
    assert_eq!(state.selected, 1);

    let (state, _) = update(state, Action::Key(KeyInput::Down));
    assert_eq!(state.selected, 1);

    let (state, diff_fx) = update(state, Action::Key(KeyInput::Enter));
    assert_eq!(
        diff_fx,
        Effect::LoadDiff {
            snapshot_id: "snap-001".to_owned(),
        }
    );

    let (state, restore_fx) = update(state, Action::Key(KeyInput::Restore));
    assert_eq!(
        restore_fx,
        Effect::PreviewRestore {
            snapshot_id: "snap-001".to_owned(),
        }
    );

    // Confirm outside RestoreConfirm must be a strict no-op.
    let (_state, confirm_fx) = update(state, Action::Key(KeyInput::Confirm));
    assert_eq!(confirm_fx, Effect::None);
}

#[test]
fn restore_confirm_requires_explicit_confirm_and_clears_token_on_cancel_or_confirm() {
    let mut state = AppState::new();
    state.snapshots = vec![sample_snapshot("snap-001", Some("base"), false)];
    state.view = View::Diff;
    state.diff_snapshot_id = Some("snap-001".to_owned());

    let preview = RestoreOutcome {
        phase: RestorePhaseOutcome::Preview,
        target_snapshot_id: "snap-001".to_owned(),
        confirm_token: Some("tok_secret_1234567890".to_owned()),
        expires_at: Some("2026-12-26T12:15:00Z".to_owned()),
        safety_snapshot_id: None,
        restored_count: 0,
        skipped_credential_count: 1,
        files: vec![RestoreFileOutcome {
            path: "opencode/opencode.json".to_owned(),
            action: RestoreActionOutcome::Restore,
            is_credential: false,
        }],
        warnings: Vec::new(),
    };

    let (state, _) = update(
        state,
        Action::RestorePreviewLoaded {
            snapshot_id: "snap-001".to_owned(),
            preview: preview.clone(),
        },
    );
    assert_eq!(state.view, View::RestoreConfirm);
    let debug_str = format!("{state:?}");
    assert!(!debug_str.contains("tok_secret_1234567890"));

    // Tab must not escape the modal confirmation dialog.
    let (state, tab_fx) = update(state, Action::Key(KeyInput::Tab));
    assert_eq!(state.view, View::RestoreConfirm);
    assert_eq!(tab_fx, Effect::None);

    // Esc cancels and clears token, returning to previous view.
    let (cancelled, cancel_fx) = update(state, Action::Key(KeyInput::Back));
    assert_eq!(cancel_fx, Effect::None);
    assert_eq!(cancelled.view, View::Diff);
    assert!(cancelled.confirm.is_none());

    // Re-open preview and confirm with `y`.
    let (state, _) = update(
        cancelled,
        Action::RestorePreviewLoaded {
            snapshot_id: "snap-001".to_owned(),
            preview,
        },
    );
    let (confirmed, apply_fx) = update(state, Action::Key(KeyInput::Confirm));
    assert_eq!(confirmed.view, View::Timeline);
    assert!(confirmed.confirm.is_none());
    assert_eq!(
        apply_fx,
        Effect::ApplyRestore {
            snapshot_id: "snap-001".to_owned(),
            confirm_token: Zeroizing::new("tok_secret_1234567890".to_owned()),
        }
    );

    // Applied outcome refreshes state and shows safety snapshot notice.
    let (after_apply, refresh_fx) = update(
        confirmed,
        Action::RestoreApplied(RestoreOutcome {
            phase: RestorePhaseOutcome::Applied,
            target_snapshot_id: "snap-001".to_owned(),
            confirm_token: None,
            expires_at: None,
            safety_snapshot_id: Some("snap-safety".to_owned()),
            restored_count: 1,
            skipped_credential_count: 1,
            files: Vec::new(),
            warnings: Vec::new(),
        }),
    );
    assert_eq!(refresh_fx, Effect::LoadAll);
    let banner = after_apply.message.as_ref().unwrap();
    assert!(!banner.is_error);
    assert!(banner.text.contains("snap-safety"));
}

#[test]
fn tab_cycles_between_timeline_and_doctor_and_q_quits_safely() {
    let state = AppState::new();
    let (state, fx) = update(state, Action::Key(KeyInput::Tab));
    assert_eq!(state.view, View::Doctor);
    assert_eq!(fx, Effect::None);

    let (state, _) = update(state, Action::Key(KeyInput::Down));
    assert_eq!(state.doctor_scroll, 1);

    let (state, _) = update(state, Action::Key(KeyInput::Tab));
    assert_eq!(state.view, View::Timeline);

    let (state, quit_fx) = update(state, Action::Key(KeyInput::Quit));
    assert!(state.should_quit);
    assert_eq!(quit_fx, Effect::Quit);
}

#[test]
fn render_empty_timeline_and_populated_timeline() {
    let empty = AppState::new();
    let empty_screen = render_to_string(&empty, 80, 20);
    assert!(empty_screen.contains("No snapshots yet"), "{empty_screen}");
    assert!(empty_screen.contains("q quit"), "{empty_screen}");

    let (populated, _) = update(
        empty,
        Action::DataLoaded {
            status: sample_status(StatusStateOutcome::Drifted, true),
            snapshots: vec![sample_snapshot("snap-2026-01", Some("before tweak"), true)],
            doctor: sample_doctor(),
        },
    );
    let pop_screen = render_to_string(&populated, 100, 24);
    assert!(pop_screen.contains("snap-2026-01"), "{pop_screen}");
    assert!(pop_screen.contains("before tweak"), "{pop_screen}");
    assert!(pop_screen.contains("drifted"), "{pop_screen}");
    assert!(pop_screen.contains("INCLUDED"), "{pop_screen}");
}

#[test]
fn render_diff_redacts_credentials_unconditionally_and_shows_hunk() {
    let state = AppState::new();
    let (state, _) = update(state, Action::DiffLoaded(sample_diff_with_redacted()));
    let screen = render_to_string(&state, 100, 24);
    assert!(screen.contains("opencode/opencode.json"), "{screen}");
    assert!(screen.contains("nord"), "{screen}");
    assert!(screen.contains("claude/.credentials.json"), "{screen}");
    assert!(screen.contains(CLI_REDACTED_MARKER), "{screen}");
    assert!(!screen.contains("SUPER_SECRET_RAW_TOKEN_VALUE"), "{screen}");
}

#[test]
fn render_restore_confirm_shows_target_preview_and_never_full_token() {
    let state = AppState::new();
    let (state, _) = update(
        state,
        Action::RestorePreviewLoaded {
            snapshot_id: "snap-restore-target".to_owned(),
            preview: RestoreOutcome {
                phase: RestorePhaseOutcome::Preview,
                target_snapshot_id: "snap-restore-target".to_owned(),
                confirm_token: Some("tok_visible12_HIDDEN_REST".to_owned()),
                expires_at: Some("2026-12-26T12:15:00Z".to_owned()),
                safety_snapshot_id: None,
                restored_count: 0,
                skipped_credential_count: 2,
                files: vec![RestoreFileOutcome {
                    path: "opencode/opencode.json".to_owned(),
                    action: RestoreActionOutcome::Restore,
                    is_credential: false,
                }],
                warnings: vec!["one file will be replaced".to_owned()],
            },
        },
    );
    let screen = render_to_string(&state, 100, 24);
    assert!(screen.contains("Confirm Restore"), "{screen}");
    assert!(screen.contains("snap-restore-target"), "{screen}");
    assert!(screen.contains("tok_visible1"), "{screen}");
    assert!(!screen.contains("HIDDEN_REST"), "{screen}");
    assert!(screen.contains("pre-restore safety snapshot"), "{screen}");
    assert!(screen.contains("y confirm"), "{screen}");
}

#[test]
fn render_doctor_view_and_narrow_terminal_do_not_panic() {
    let state = AppState::new();
    let (state, _) = update(
        state,
        Action::DataLoaded {
            status: sample_status(StatusStateOutcome::Clean, false),
            snapshots: vec![sample_snapshot("snap-001", Some("ok"), false)],
            doctor: sample_doctor(),
        },
    );
    let (state, _) = update(state, Action::Key(KeyInput::Tab));
    let wide = render_to_string(&state, 100, 26);
    assert!(wide.contains("claude-cleanup-period"), "{wide}");
    assert!(wide.contains("hook-matcher-syntax"), "{wide}");
    assert!(wide.contains("hook-wiring"), "{wide}");
    assert!(wide.contains("omarchy"), "{wide}");
    assert!(wide.contains("broken"), "{wide}");

    let narrow = render_to_string(&state, 40, 12);
    assert!(narrow.contains("q quit"), "{narrow}");
}

#[test]
fn non_tty_guard_rejects_missing_stdin_or_stdout_terminal() {
    for (stdin_tty, stdout_tty) in [(false, false), (false, true), (true, false)] {
        let err = super::ensure_interactive_tty(stdin_tty, stdout_tty).unwrap_err();
        assert!(
            err.message.contains("interactive terminal"),
            "{}",
            err.message
        );
    }
    assert!(super::ensure_interactive_tty(true, true).is_ok());
}

#[test]
fn map_key_event_ignores_release_and_maps_navigation_and_ctrl_c() {
    use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

    let release = KeyEvent::new_with_kind(
        KeyCode::Char('y'),
        KeyModifiers::NONE,
        KeyEventKind::Release,
    );
    assert_eq!(super::map_key_event(release), None);

    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(super::map_key_event(ctrl_c), Some(KeyInput::Quit));
    assert_eq!(
        super::map_key_event(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE)),
        Some(KeyInput::Down)
    );
    assert_eq!(
        super::map_key_event(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE)),
        Some(KeyInput::Up)
    );
    assert_eq!(
        super::map_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE)),
        Some(KeyInput::Restore)
    );
    assert_eq!(
        super::map_key_event(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
        Some(KeyInput::Confirm)
    );
    assert_eq!(
        super::map_key_event(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)),
        Some(KeyInput::Cancel)
    );
    assert_eq!(
        super::map_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        Some(KeyInput::Back)
    );
    assert_eq!(
        super::map_key_event(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
        Some(KeyInput::Tab)
    );
}

#[test]
fn tui_ops_round_trip_redacts_diff_and_requires_two_phase_restore() {
    let temp = TempDir::new().unwrap();
    let ctx = test_ctx(&temp);
    let opencode_dir = ctx.paths.config_root.join("opencode");
    fs::create_dir_all(&opencode_dir).unwrap();
    let cfg_path = opencode_dir.join("opencode.json");
    fs::write(&cfg_path, r#"{"theme":"old"}"#).unwrap();

    // Also include a tracked credential file (with opt-in enabled) to prove
    // the TUI diff always redacts credentials unconditionally.
    let claude_dir = ctx.paths.home_dir.join(".claude");
    fs::create_dir_all(&claude_dir).unwrap();
    let cred_path = claude_dir.join(".credentials.json");
    let raw_secret = "sk-proj-SYNTHETICTESTSECRETVALUE1234567890ABCD";
    fs::write(&cred_path, format!(r#"{{"token":"{raw_secret}"}}"#)).unwrap();
    let cfg = bak_core::AppConfig {
        include_credentials: true,
        include_credentials_enabled_at: Some(1_700_000_000),
        ..bak_core::AppConfig::default()
    };
    ctx.save_config(&cfg).unwrap();

    let snap = crate::ops::use_case_snap(
        &ctx,
        &crate::ops::SnapInput {
            label: Some("initial".to_owned()),
            reason: SnapshotReason::Manual,
            if_changed: false,
        },
        1_700_000_000,
    )
    .unwrap();
    let snap_id = snap.data.snapshot_id.unwrap();

    fs::write(&cfg_path, r#"{"theme":"new"}"#).unwrap();
    fs::write(&cred_path, format!(r#"{{"token":"{raw_secret}X"}}"#)).unwrap();

    let loaded = super::load_all_action(&ctx, 1_700_000_010);
    let (state, _) = update(AppState::new(), loaded);
    assert_eq!(state.snapshots.len(), 1);
    assert_eq!(state.snapshots[0].id, snap_id);

    let diff_action = super::load_diff_action(&ctx, snap_id.clone());
    let (state, _) = update(state, diff_action);
    assert_eq!(state.view, View::Diff);
    let rendered_diff = render_to_string(&state, 100, 24);
    assert!(rendered_diff.contains("opencode.json"), "{rendered_diff}");
    assert!(
        rendered_diff.contains(CLI_REDACTED_MARKER),
        "{rendered_diff}"
    );
    assert!(!rendered_diff.contains(raw_secret), "{rendered_diff}");

    let preview_action = super::preview_restore_action(&ctx, snap_id, 1_700_000_020);
    let (state, _) = update(state, preview_action);
    assert_eq!(state.view, View::RestoreConfirm);
    // Live file must remain untouched during preview.
    assert_eq!(fs::read_to_string(&cfg_path).unwrap(), r#"{"theme":"new"}"#);

    let (state, apply_fx) = update(state, Action::Key(KeyInput::Confirm));
    let Effect::ApplyRestore {
        snapshot_id,
        confirm_token,
    } = apply_fx
    else {
        panic!("expected ApplyRestore effect");
    };
    let applied_action =
        super::apply_restore_action(&ctx, snapshot_id, &confirm_token, 1_700_000_030);
    let (state, reload_fx) = update(state, applied_action);
    assert_eq!(reload_fx, Effect::LoadAll);
    assert_eq!(state.view, View::Timeline);
    assert_eq!(fs::read_to_string(&cfg_path).unwrap(), r#"{"theme":"old"}"#);
}

#[test]
fn restore_preview_rejects_unexpected_phase_or_missing_token() {
    let state = AppState::new();
    let (state, _) = update(
        state,
        Action::RestorePreviewLoaded {
            snapshot_id: "snap-1".to_owned(),
            preview: RestoreOutcome {
                phase: RestorePhaseOutcome::Applied,
                target_snapshot_id: "snap-1".to_owned(),
                confirm_token: Some("tok".to_owned()),
                expires_at: None,
                safety_snapshot_id: None,
                restored_count: 0,
                skipped_credential_count: 0,
                files: Vec::new(),
                warnings: Vec::new(),
            },
        },
    );
    assert_eq!(state.view, View::Timeline);
    assert!(state.confirm.is_none());
    assert!(state.message.as_ref().unwrap().is_error);

    let (state, _) = update(
        state,
        Action::RestorePreviewLoaded {
            snapshot_id: "snap-1".to_owned(),
            preview: RestoreOutcome {
                phase: RestorePhaseOutcome::Preview,
                target_snapshot_id: "snap-1".to_owned(),
                confirm_token: None,
                expires_at: None,
                safety_snapshot_id: None,
                restored_count: 0,
                skipped_credential_count: 0,
                files: Vec::new(),
                warnings: Vec::new(),
            },
        },
    );
    assert_eq!(state.view, View::Timeline);
    assert!(state.confirm.is_none());
    assert!(state.message.as_ref().unwrap().is_error);
}
