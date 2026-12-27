# Changelog

All notable changes to bak-cli will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [2.2.0] - 2026-12-26

Minor feature release adding the optional `bak ui` terminal UI behind the off-by-default `ui` Cargo feature, a synthetic README showcase image, and a `bak-core` proptest stability fix.

### Added

- **Optional `bak ui` terminal UI (PR #55, `b857180`):** added `crates/bak-cli/src/tui/` (`app.rs`, `render.rs`, `mod.rs`, `tests.rs`) powered by `ratatui 0.30.2` and `crossterm 0.29.0` gated behind `ui` (**OFF by default**; `default = ["mcp"]` keeps both crates out of default builds). Pure Elm state machine (`Zeroizing<String>` `confirm_token` redacted in `Debug`), RAII `TerminalGuard` cleanup on drop/unwind, unconditionally redacted diffs (`show_secrets: false`, `interactive_tty: false`, never inspecting `file.hunk` when `file.redacted == true`), Doctor & two-phase RestoreConfirm views, narrow-terminal layout (`40x12`), interactive TTY check (exits `2` when piped), and CI `cargo test -p bak-cli --features ui --locked` across Linux, macOS, and Windows.
- **README CLI/TUI showcase image (PR #56, `efa05dd`):** added `docs/showcase.png` (`1200x675`, synthetic data only) illustrating `bak init --dry-run`, `bak doctor`, `bak snap --if-changed`, redacted `bak diff`, and optional `bak ui` while preserving `mcp-name: io.github.danielxxomg/bak`.

### Fixed

- **`bak-core` traversal proptest flake (PR #57, `4d65ab8`):** added `prop_assume!(!is_windows_reserved_name(&prefix) && !is_windows_reserved_name(&suffix))` to `canonical_rel_path_rejects_parent_traversal_anywhere` in `crates/bak-core/src/types.rs` (matching `923786f`) so random `con`/`nul`/`com1`/`lpt1` segments no longer return `Err(ReservedDeviceName)` ahead of `Err(TraversalSegment)`.

### Changed

- **Release metadata:** bumped workspace version, internal crate path dependencies, `server.json`, and `Cargo.lock` (workspace crates only) to `2.2.0` without upgrading external dependencies.

## [2.1.0] - 2026-12-26

Feature and hardening release adding Wave 2 onboarding/migration UX, echo-free interactive passphrase prompts, verified cross-OS harness paths, Windows static CRT packaging, embedded SBOMs, Clean Architecture decoupling, and automated supply-chain/DRY/coverage gates.

### Added

- **Silent-data-loss checks in `bak doctor` (`8b8433d`, `c5e0f94`):** read-only bounded `1 MiB` (`OsFs::read_file_bounded`, non-deref) inspection of Claude `cleanupPeriodDays`, comma-joined hook matchers, and executable hook wiring across selected harness override roots without echoing commands or touching credentials.
- **Non-destructive `bak init` wizard (`afe4f69`, `c5e0f94`):** idempotent onboarding flow; `--dry-run` is always read-only, `--json` and non-TTY invocations stay strictly read-only unless `--yes` is supplied, `ScheduleStatus::Unknown` refuses overwrite, missing stores initialize independently on consent, and `dry_run` accurately reflects whether mutations occurred.
- **Immutable encrypted `bak export --to <dir>` (`69857c0`, `c5e0f94`):** mandatory `age`-encrypted bundles published atomically via `OsFs::publish_no_clobber` (Unix `linkat` / Windows `hard_link`) with `0600` basename-only `.sha256` sidecars, staging drop-guards, and bundle cleanup on sidecar failure.
- **Selective `bak import --agent <slug>` & cross-OS remap preview (`e1ee48e`, `c5e0f94`):** repeatable `--agent` filter bound into `PendingTokenRecord.paths`, validated optional `source_platform` (`linux` | `macos` | `windows`) on backward-compatible `BUNDLE_FORMAT_VERSION = 1`, placeholder-only `{{HOME}}`/`{{CONFIG}}`/`{{DATA}}` targets (`None` with redacted warning for external overrides), username-redacted foreign-path warnings, and post-decryption token TTL clock sampling. Dedicated `ImportData`/`ImportFileWire` keep `bak restore`/`undo` JSON exact keys frozen for `wire/v1` clients.
- **Echo-free `--passphrase-prompt` (`01f0fe1`, `8e14c96`):** added `crates/bak-os/src/tty.rs` with RAII `EchoGuard` (`rustix::termios` safe API on Unix, scoped Win32 console calls on Windows), `stderr` prompts, `Zeroizing<Vec<u8>>` buffers, constant-time confirmation compare, and non-TTY hints pointing to `--passphrase-stdin` (zero new external crates; `export` prompts before creating store/snapshot).
- **Complete `wire/v1` schemas (`905dec2`, `c5e0f94`):** added `config`, `export`, `hook`, `import`, `init`, and `schedule` Draft 2020-12 schemas and added `"init"` to `envelope.schema.json`.
- **CI audit, DRY, coverage & release hardening (`b48c00f`, `0f5b505`, `7917c6c`):** added `security-audit` (`cargo-deny`, `cargo-audit`, `cargo-machete`, `zizmor`, `actionlint`, `gitleaks` with 88 commit-pinned synthetic/public fingerprints in `.gitleaksignore`, and SRI-verified `jscpd-linux-x64-gnu-5.4.4`), per-crate `llvm-cov` floors (`workspace >= 80%`, `bak-core >= 95%`, `bak-cas >= 85%`, `bak-os >= 80%`), `cargo-auditable@0.7.8` SBOM builds in `release.yml`, and a stdlib PE32+ import-table check rejecting dynamic `vcruntime*.dll` imports.

### Fixed

- **Windows static CRT for standalone portable zips (`7917c6c`):** enabled `-C target-feature=+crt-static` for both `x86_64-pc-windows-msvc` and `aarch64-pc-windows-msvc` in `.cargo/config.toml`, fixing WinGet `microsoft/winget-pkgs#518245` (`0xC0000135` / `STATUS_DLL_NOT_FOUND` on `VCRUNTIME140.dll` before `main()`).
- **Accurate `restored_count` (`f8d504b`):** skipped unchanged regular files during restore/undo (checking kind, size, Unix mode, and exact bytes) so `restored_count` reflects actual writes and rollback touches only modified entries.
- **Verified cross-OS harness paths (`070fed0`, `675747f`):** updated macOS `opencode` root to `~/.config/opencode` (with legacy `opencode/` prefix matching), added `~/.kilo` `rules/` split for Kilo Code with `is_allowed_live_copy_source` confinement, added `/usr/share/omarchy/default/agents/skills/*` to Cursor hard skips, and documented upstream Codex `prompts/` and Antigravity/Agents findings.
- **Test env-override isolation (`a46d024`):** exported `HARNESS_OVERRIDE_ENV_VARS` from `bak-os`, captured overrides once in `AppContext::from_process()`, and eliminated `resolve_harness_roots_from_process` leaks in `bak-cli`.
- **Subprocess coverage collection (`0f5b505`):** preserved `LLVM_PROFILE_FILE` across `env_clear()` in `tests/cli_e2e.rs`.

### Changed

- **Clean Architecture & DRY refactors (`debd6ca`, `ff53fa9`, `70d84fc`, `99df4a5`):** split `ops.rs` (4,911 lines) into 8 focused modules under `crates/bak-cli/src/ops/` returning plain `*Outcome` DTOs with `ops/wire_map.rs` handling all CLI wire conversions, shared `collect_restore_entries` between restore preview and apply, and deduplicated `bak-cas`/`bak-os` helpers.
- **Expanded unit tests (`9508a39`, `907d180`, `ccbb4b5`):** added isolated tests across `format.rs`, `mcp_adapter.rs`, `bak-core`, `bak-cas/src/diff.rs`, and `bak-os/src/scheduler.rs` (`workspace 82.75%`, `bak-core 95.63%`, `bak-cas 85.73%`, `bak-os 82.98%`).
- **Release metadata:** bumped workspace version, internal crate path dependencies, `server.json`, and `Cargo.lock` (workspace crates only) to `2.1.0` without upgrading external dependencies.

## [2.0.1] - 2026-12-25

Patch release addressing WinGet validation, scheduler heartbeat reporting, CAS durability verification, snapshot performance, and packaging/docs alignment.

### Fixed

- **Bare `bak` exits `0` (`5bcda3e`):** made the top-level subcommand optional in `crates/bak-cli/src/cli.rs` and printed help to stdout before loading `AppContext` in `crates/bak-cli/src/main.rs`, resolving WinGet `Validation-Executable-Error` (exit code `2`) in minimal environments.
- **Scheduler heartbeat on quiet runs (`b83b1ca`):** `use_case_snap` now updates `state/scheduler.json` (`last_run_unix`) on every `SnapshotReason::Scheduled` run, including quiet `--if-changed` runs where `created == false`, preserving `interval_seconds` and clearing false `stale` / overdue warnings in `status` and `doctor`.
- **CAS blob verification before dedup (`3bd43d7`):** `FlatCasStore::put_blob_inner` verifies existing blobs (minimum RFC 1952 gzip size, deflate magic header, bounded decompression, and byte equality against `raw`) before deduplicating, atomically repairing torn 0-byte, truncated, zero-filled, or tampered blobs with durable `write_atomic` while preserving `write_atomic_deferred` batch `syncfs` on normal writes.
- **Snapshot performance & bounds (`440ed77`):** batched Linux CAS `syncfs` via `write_atomic_deferred`/`sync_root`, capped collected authored files at 10 MiB with warnings, and skipped `omarchy` `.git` directories.
- **Windows proptest hygiene (`923786f`):** excluded Windows reserved device names in the `case_fold` proptest.

### Changed

- **CLI & packaging alignment (`7aeef5c`):** bumped `packaging/winget/*.yaml.in` schema from `1.10.0` to `1.28.0`, removed unimplemented `--passphrase-prompt` flags from `export` and `import` (plus their dead `UnsupportedOperation` branches), clarified `AGENTS.md` trait seams (`bak-core` vs `BakService` in `bak-mcp`) and error handling (no `anyhow`), and replaced the overstated architecture line in the `2.0.0` changelog entry.
- **Release metadata:** bumped workspace version, internal crate path dependencies, `server.json`, and `Cargo.lock` to `2.0.1` without upgrading external dependencies.

## [2.0.0] - 2026-12-25

First stable GA release of the `bak` v2 clean-slate Rust rewrite, promoted to GitHub Latest (legacy Go v1 is preserved at git tag `archive/v1.5.0-rc3`).

### Added

- **Windows protected user-SID-only DACLs (`965726d`, `8c3ae6d`, `1bacd0e`):** `bak-os` enforces and verifies `SE_DACL_PROTECTED`, non-empty, non-inherited `ACCESS_ALLOWED_ACE` entries restricted to the current process user SID on private store directories (via `OpenProcessToken`/`GetTokenInformation` and `SetNamedSecurityInfoW`/`GetNamedSecurityInfoW`, with `windows-sys` ACL features scoped in `b1cd813`). `bak status` and `bak doctor` report the verified ACL status.
- **Go `age` v1.4.0 post-quantum interop suite (`e98dea7`, `863ddb7`):** added a pinned `pq-interop` CI job and bidirectional integration tests in `crates/bak-cas/tests/pq_interop.rs` verifying hybrid `mlkem768x25519` bundle interoperability between `bak` (`age 0.13.0`) and Go `age v1.4.0`.
- **Wired `SymlinkPolicy` (`480b3c2`):** `bak-cli` now applies all configured `SymlinkPolicy` modes (`platform-default`, `preserve-relative`, `copy-content`, `skip`) across collection, diff/restore, and import workflows while keeping non-dereferencing symlink safety invariants intact.

### Changed

- **Use-case decoupling (`480b3c2`):** decoupled MCP adapter use cases from CLI internals in `crates/bak-cli/src/mcp_adapter.rs` and `crates/bak-cli/src/ops.rs`, keeping the strict 5-crate DAG, 3 domain trait seams in `bak-core` (`SafeFs`, `Scheduler`, `BundleCipher`), and the `BakService` adapter boundary in `bak-mcp`.
- **Explicit bundle cipher finalization (`863ddb7`):** updated `AgeCipher` and bundle export in `crates/bak-cas/src/bundle.rs` to use `encrypt_writer_checked` and explicitly call finalization so sink/footer errors are surfaced rather than swallowed on drop.
- **GA release metadata:** bumped workspace and internal crate path dependencies to `2.0.0`, updated `server.json` to `2.0.0` (active GA, removing `releaseChannel: "prerelease"`), and aligned `README.md` and `docs/RELEASE.md`.

### v2.0.0 Stability Summary

- **Architecture & safety:** 5-crate zero-C/C++ Rust workspace (`bak-core`, `bak-cas`, `bak-os`, `bak-mcp`, `bak-cli`), `unsafe_code = "forbid"` outside audited Win32 shims in `bak-os`, credential policy OFF by default across snapshots/undo/export, double-lock `age` encryption for credential exports, two-phase `confirm_token` + `pre-restore` safety snapshots, read-only `bak/v2/config.toml`, and bounded 6-tool redacted stdio MCP server (`bak mcp`, single-thread `tokio` isolated to MCP).
- **Verified pre-GA smoke metrics (`1bacd0e`, isolated real release binary):** `6.3 MiB` (`6605032` B) binary; `bak hook pre-edit --agent claude` ran in `0.75–0.96 ms` on unwatched misses, `1.78 ms` on cold snapshot, and `1.30–1.59 ms` on warm debounced hits (all well under the `20 ms` gate); `12/12` live `wire/v1` parser compatibility verified across `omarchy-bak-plugin` and `bak-vscode`.

## [2.0.0-alpha.3] — 2026-12-25

Wave 1 pre-release on the `bak` v2 Rust line (`v1.4.1` remains GitHub Latest until v2 GA). `v2.0.0-alpha.2` remained an unpublished draft while Windows CI failures were resolved.

### Fixed

- **Windows CI 3/3 green:** removed unused `SystemTime` import on Windows in `crates/bak-os/src/fs.rs` (`9ed9e35`), gated Unix-only imports in `crates/bak-os/tests/paths_and_walk.rs` for Windows clippy (`3006767`), and isolated Windows env/path handling in `crates/bak-cli/tests/cli_e2e.rs` (`ef9de6e`).
- **Q1 release-prep fixes:** consolidated release hardening, error/hint hygiene, and metadata alignment ahead of `alpha.3` tagging.
- **`deny.toml` `secrecy` policy:** switched `[bans.deny]` entries to modern `crate =` syntax and added a scoped `wrappers = ["age-core"]` exception for transitive `secrecy v0.10.3` (pulled via `age 0.13.0`; never imported by `bak-*`).

### Changed

- **Workspace & crates.io metadata:** bumped workspace and internal path dependency versions to `2.0.0-alpha.3`, and added `readme = "../../README.md"` (ensuring visible `mcp-name: io.github.danielxxomg/bak` on crates.io), `keywords`, and `categories` across all 5 crates.
- **GitHub Actions hardening & upgrades:** upgraded `actions/checkout` (`v7.0.1`), `actions/upload-artifact` (`v7.0.2`), `actions/download-artifact` (`v8.0.2`), migrated `actions/attest-build-provenance@v3` to `actions/attest` (`v4.2.2`, `node24`), SHA-pinned all workflow actions including `dtolnay/rust-toolchain`, and added `.github/dependabot.yml` for `cargo` and `github-actions`.
- **Packaging templates:** updated `packaging/aur/PKGBUILD.in` to install `server.json` and `schemas/v1/`, and split `packaging/winget/` into the 3-file `microsoft/winget-pkgs` template format (`danielxxomg.bak.yaml.in`, `danielxxomg.bak.installer.yaml.in`, `danielxxomg.bak.locale.en-US.yaml.in`) with uppercase SHA-256 placeholders.

### Docs & Security

- Rewrote `SECURITY.md` for `bak` v2 (replacing legacy Go v1 documentation), including the `alpha.3` Windows DACL presence-check honesty note.
- Updated `server.json` (`2.0.0-alpha.3`, fixed `publishNotes`) and `docs/RELEASE.md` (AUR `bak-cli-bin`, Omarchy Marketplace `preview.gif` at HEAD `9919679adf7c`, Azure DevOps global PAT retirement `2027-01-27`, `v1.4.1` / `bak-cli-tap` pinned until GA, and `mcp-publisher validate` + `readme` requirement).

## [2.0.0-alpha.2] — 2026-12-25 *(unpublished draft)*

Cross-OS release candidate tagged at `1a5039d`; held as an unpublished draft due to Windows clippy and test-isolation failures fixed in `alpha.3`.

### Fixed

- Fixed macOS `RawMode`, Windows unused import, and `etcetera` strategy in `bak-os` (`1a5039d`).

## [2.0.0-alpha.1] — 2026-12-25

Initial `bak` v2 Wave 1 Rust contract freeze (clean-slate rewrite replacing legacy Go v1, archived at `archive/v1.5.0-rc3`).

### Added

- 5-crate Rust workspace (`bak-core`, `bak-cas`, `bak-os`, `bak-mcp`, `bak-cli`) with strict DAG boundaries and 3 trait seams (`SafeFs`, `Scheduler`, `BundleCipher`).
- Flat content-addressed store (`sha2` + `flate2/zlib-rs`), secret scanner, hybrid post-quantum `age 0.13.0` (`mlkem768x25519`) encrypted bundles, and bounded bundle codec.
- Hardened cross-OS filesystem (`O_NOFOLLOW` / Win32 reparse checks, `File::try_lock`), 3 native OS schedulers (`bak snap --if-changed`), and isolated `TestEnv`.
- Optional 6-tool stdio MCP server (`rmcp` + single-thread `tokio`, always redacts secrets, omits export/import/config/schedule) and synchronous `bak` CLI (`--json` `wire/v1`, `bak hook` fast path, `bak/v2/config.toml` read-only loading).
- `schemas/v1/` JSON schemas and golden fixtures, draft `server.json`, 3-OS CI, 6-target native release workflow with Sigstore attestations, and wave-1 packaging templates.

---

## Legacy v1 (Go) — Archived at `archive/v1.5.0-rc3`

## [1.5.0-rc3]

Fixes the two defects found while validating rc2 on real configuration, and clears the reported vulnerabilities.

- `--preset full` no longer fails when skills are symlinked. Scanning followed no symlinks at all: a symlinked skill directory was hashed as a file and the run died with `is a directory`, which made the whole `full` preset unusable on machines that share skills. Symlinks inside the home directory are now traversed, broken ones are skipped, and cycles cannot loop.
- The Codex adapter covered only 4 files, so a full backup captured one file from `~/.codex`. It now covers the conventional config, instruction and hook files including `AGENTS.md`, which the default `quick` preset backs up too. Runtime state (SQLite databases, session history, caches) stays excluded by allowlist.
- `bak` now backs up its own configuration at `~/.config/bak/`, including custom YAML adapter definitions. Credentials inside it are redacted like any other secret-bearing file, so restoring requires re-entering them. The backup repository `~/.bak` is never an input.
- Built with Go 1.26.9. `govulncheck` had reported 9 reachable vulnerabilities against rc2's toolchain. Release binaries were affected; this release is not.


### Security

- **Go 1.26 and patched `golang.org/x/net`** — `govulncheck` reported 9 vulnerabilities reachable from this codebase: the `golang.org/x/net` module at `v0.56.0` and the Go standard library `net/http` at `go1.25.14`. The dependency fix is only available in `golang.org/x/net v0.60.0`, which itself requires Go 1.26, so the two could not be separated. The module floor moves from Go 1.25 to Go 1.26. Release binaries are unaffected: GoReleaser compiles them, so only people building from source need Go 1.26 or newer.

## [1.5.0-rc2]

First release candidate carrying the restore safety work. Backups now protect config files whose contents contain credentials: such files are stored with `<YOUR_SECRET>` placeholders instead of being dropped, under manifest schema `0.5.0`. Restoring a redacted file overwrites the live file's real secrets with placeholders, and the dry-run and restore report both say so.

### Security

- **Redacted-in-place backup for files containing secrets** — Configuration files containing recognized secret patterns are no longer dropped from backups. Instead, secrets are replaced in-place with `<YOUR_SECRET>` placeholders in the backup payload while preserving structural settings, indentation, sibling keys, and comments. A companion `.env.example` is generated to list what credentials must be re-entered. Manifest schema 0.5.0 tracks `redacted: true` and `secret_count`.
- **Restore tradeoff reporting** — Restoring a redacted file overwrites the live file's real secrets with placeholders, requiring the user to re-enter them. Dry-run previews label these items as `[redacted]` and emit a clear warning; the final restore report lists each restored file with placeholders and explicitly states that secrets must be re-entered by hand.
- **Restore rollback on failure** — Restore captures the affected target state in a private per-operation repository under `~/.bak/recovery/<id>/` before touching any file. On the first copy or permission failure it stops, attempts to roll back every target it touched (including the partially written failing file), preserves the evidence for manual recovery, and returns an error even when the rollback succeeds. Recovery storage is isolated from the cloud-pushable `~/.bak/backups/<id>` archives and is never uploaded.
- **`bak undo` reverts real target files and refuses drift** — `bak undo` restores the pre-restore contents, permission bits and file absence, and aborts with exit code 1 and zero writes if any target changed after the restore. History is preserved with a linear commit in the recovery repository; there is no `--force` bypass and no history rewriting.
- **Case-insensitive path containment** — Restore validated that a target stayed inside the backup directory using a case-sensitive prefix comparison while the manifest validator case-folded. A case variant could therefore bypass the boundary check on case-insensitive filesystems. Both sides now compare case-folded canonical paths.
- **Interactive wizard refuses to start without a terminal** — `tuiRunWizard` started a Bubble Tea program with no TTY check, unlike every other interactive entry point, so a non-interactive invocation blocked on input instead of failing fast.
- **Mandatory restore integrity verification** — Manifest and SHA-256 checksum validation cannot be bypassed. The `--force` flag skips interactive confirmation only, never integrity checks.
- **Fail-closed push encryption gating** — `bak push` fails closed when a profile is missing, unknown, or if no profiles are configured, preventing accidental plaintext uploads.
- **Masked encryption password input** — Terminal password prompts now suppress echo via `golang.org/x/term`, and empty passwords from environment variables or interactive prompts are rejected immediately with actionable guidance.
- **Expanded secret detection patterns** — Backup engine detects additional token families: GitHub OAuth (`gho_*`), user-to-server (`ghu_*`), server-to-server (`ghs_*`), and refresh tokens (`ghr_*`), plus Slack bot (`xoxb-*`) and user (`xoxp-*`) tokens.

### Added

- **Restore version compatibility checks** — Restore warns when the backup was produced by a different `bak` version (including an unknown or `dev` build) and fails closed when the manifest schema is newer than the supported one, before any target write or recovery side effect.
- **Eight-stage real-binary journey matrix** — `TestJourneyMatrix` drives the compiled binary through discovery, mutation/deletion, dry-run no-write, apply byte and permission correctness, verification, tampered-payload rejection, partial failure with honest applied/reverted/unresolved reporting, and real recovery. It asserts exit codes and on-disk bytes rather than file existence, and runs in CI on Linux, macOS and Windows.

### Fixed

- **CI gates that reported success without doing anything** — The test matrix declared `os` only inside `include`, so GitHub collapsed it to a single macOS job and `go test` never ran on Linux or Windows. The required GGA review checked out the pull-request merge ref, leaving the review range empty, so it printed "No matching files changed in PR" and passed in about eleven seconds. Both gates now execute, and the GGA workflow fails explicitly if a review turns out to be vacuous.
- **Windows test isolation** — Several tests set only `HOME`, but the user home directory is read from `USERPROFILE` on Windows, so they resolved the real user home and failed. They now use the project's `configtest.SetConfigHome` helper across all three platforms.
- **Tests that launched a live terminal UI** — Unit tests relied on the host terminal probe to stay non-interactive. On Windows runners that probe can report a terminal, so tests started real Bubble Tea programs and blocked until the ten-minute test timeout, which silently skipped every dependent CI job. The `cmd` test package now forces non-interactive mode and restores every mutated global.
- **Restore error aggregation** — Restores now aggregate all file copy and chmod errors into a multi-error and exit with a non-zero status instead of silently returning success.

### Changed

- **Release candidates are published as pre-releases** — GoReleaser now marks `-rc`, `-beta` and `-alpha` tags as GitHub pre-releases. Previously `v1.5.0-rc1` was published as a regular release and surfaced as "Latest".
- **Backup listing and restore picker moved out of `cmd/`** — Backup discovery and manifest loading now live in `actions.ListBackupsAction`, and the interactive picker in `internal/tui/screens.RestorePickerModel`, so `cmd/` only translates cobra types into action parameters. `internal/actions` imports neither cobra nor the TUI packages.
- **Manifest schema 0.5.0 with redacted-in-place secret protection** — Backups now bump manifest schema to `0.5.0`, recording `redacted: true` and `secret_count` for files containing secrets. Schemas `0.3.0` and `0.4.0` remain supported.
- **Manifest schema 0.4.0 with permission preservation** — Backups now record portable file mode bits in manifest schema `0.4.0` and reapply them on restore. Legacy `0.3.0` manifests without mode metadata restore in degraded mode with an explicit report rather than claiming exact permission restoration.

## [1.4.1] — 2026-06-16

### Fixed

- Corrected misleading E2E testscripts (`backup_restore_roundtrip`, `diff_two_backups`,
  `backup_verify_roundtrip`) that asserted stale behavior instead of exercising real
  round-trips. All three now run actual commands and verify output.
- goimports formatting in `cmd/schedule_test.go`.

### Added

- **Cloud sync integration test** — `internal/actions/cloud_sync_test.go` exercises
  full push→pull round-trip with `MockProvider`, including error paths (401, 404).
- **TUI smoke tests** — `tests/e2e/smoke_test.go` verifies binary launches without
  panic (`--help`, no-args fallback, unknown command).
- **Schedule happy-path tests** — table-driven tests with mock scheduler injection
  for create, list, and remove operations.
- **Error path tests** — `TestRunExport_CreateError` and `TestCreateTarGz_GzipCloseError`
  covering previously untested failure modes.
- **Config isolation** — all schedule tests now use `cmdDeps` injection instead of
  depending on real `~/.config/bak/`.

### Docs

- Fixed test badge, scoop bucket URL, security version references, and project
  structure in README.

## [1.4.0] — 2026-06-16

### Added

- **Full interactive TUI** — bare `bak` (no args) launches a Rose Pine-themed
  dashboard with keyboard-driven navigation across 8 screens:
  - **Dashboard** — table view of local backups with search filtering
  - **Cloud** — provider status, sync state, push/pull actions
  - **Health** — async checks for config, git, cloud connectivity
  - **Settings** — toggle options (provider, theme, auto-sync, verbose)
  - **Progress** — spinner + progress bar for async operations
  - **Shortcuts** — keybinding reference overlay
  - **Welcome** — first-run onboarding screen
  - **Pick/Wizard** — migrated to shared TUI theme
- **Toast notifications** — non-blocking feedback for actions (backup complete,
  push success, errors) with auto-hide after 3 seconds.
- **Search filtering** — `SetFilter()` on dashboard with case-insensitive substring
  matching across all columns. Activated with `/`, deactivated with `Esc`.
- **Action dispatch** — `RouteSelection()` pure function routes TUI menu selections
  to cobra actions (backup, restore, push, pull) after TUI exit.
- **`internal/tui/` package** — organized into:
  - `styles/` — Rose Pine palette (11 semantic colors), package-level lipgloss styles,
    ASCII logo with gradient, frame helper
  - `components/` — reusable stateless renderers (menu, checkbox, radio, help, toast, search)
  - `screens/` — screen-specific models and layout logic
  - `model.go` — root model with 8-screen routing, lazy sub-model init, WindowSizeMsg forwarding
  - `dispatch.go` — `RouteSelection()` pure function for post-TUI action routing
  - `deps.go` — `Deps` struct for dependency injection, `MenuSelection` type
- **Bubbletea v2 integration** — `charm.land/bubbletea/v2 v2.0.7`,
  `charm.land/lipgloss/v2 v2.0.3`, `charm.land/bubbles/v2 v2.1.0` (table, spinner,
  progress, textinput).
- **TUI responsiveness** — handles `tea.WindowSizeMsg`, stores width/height, adapts
  bordered content to terminal dimensions, shows "terminal too small" below 20×10.

### Changed

- `cmd/root.go` — bare `bak` now launches TUI when no args and isTTY, falls back
  to cobra help otherwise.
- `cmd/tty.go` — `defaultRunTUI` creates `tui.NewModel(deps)`, runs `tea.Program`,
  then dispatches via `tui.RouteSelection()`.
- `cmd/pick.go` and `cmd/wizard.go` migrated to shared TUI theme and components
  (visual consistency, no behavior change).

## [1.3.0] — 2026-06-08

### Added

- **Config-driven plugin system** — Custom backup presets and adapters via YAML
  declarations. No Go code required to extend bak-cli with new tools or categories.
  - `~/.config/bak/presets/*.yaml` — define custom backup presets with name and
    category list. Use `bak backup --preset <name>` to invoke.
  - `~/.config/bak/adapters/*.yaml` — define custom adapters with config paths
    and category patterns. Auto-detected alongside built-in adapters.
  - `--override` flag on `backup` and `restore` commands — prefer custom YAML
    presets/adapters over same-named built-ins.
  - See `examples/presets/custom.yaml` and `examples/adapters/myapp.yaml` for
    annotated samples.
- **`internal/presets` package** — YAML preset loader (`LoadFromDir`) with type
  definitions (`YAMLPreset`, `YAMLMetadata`). `ResolveAll()` merges custom and
  built-in presets with conflict detection.
- **`internal/adapters` YAML support** — `ConfigAdapter` implementing the
  `Adapter` interface for tools declared in YAML. `LoadYAMLAdapters()` scans
  and parses adapter definitions. `RegisterOrReplace()` handles override logic.
- **`internal/adapters/register` package** — `LoadYAMLAdapters()` wraps
  `adapter.LoadYAMLAdapters()` with registry integration and override warnings.
- **Backup scheduling** — `bak schedule` commands manage OS-native backup schedules
  using crontab on Unix and schtasks on Windows. Schedules run `bak backup && bak push`
  for a profile at configurable intervals.
  - `bak schedule create <profile> --every daily|weekly|every-12h|every-6h`
  - `bak schedule list` — table view of all active bak-cli schedules
  - `bak schedule remove <profile>` — delete a scheduled task
- **`internal/schedule` package** — `Scheduler` interface with platform-specific
  implementations (`CronScheduler` on Unix, `SchtasksScheduler` on Windows) using
  build tags. Includes `MockScheduler` for testing.
- **Schedule configuration** — `config.ScheduleConfig` struct with `Enabled` and
  `Interval` fields stored per profile. Schedule state is persisted in config.json
  alongside the OS-native task.
- **Interactive wizard** — `bak profile create --interactive` and `bak login --interactive`
  launch a step-by-step TUI wizard (Bubble Tea) for provider selection, preset choice,
  adapter toggling, and category selection. Keyboard-driven with arrow keys, space to
  toggle, enter to advance.
- **`cmd/wizard.go`** — `wizardModel` (bubbletea.Model) with 5-step flow: provider →
  preset → adapters → categories → confirm. Shared by profile create and login commands.
- **`--interactive` flag** on `profile create` and `login` commands — launches the
  wizard instead of requiring CLI flags. Provider list auto-populated from configured
  providers.
- **`bak verify <id>` command** — verifies backup integrity by checking SHA-256 hashes
  of every file in the manifest against files on disk. Exits 0 on success, 1 on first
  hash mismatch. Supports `--verbose` for per-file progress.
- **`bak diff <id1> <id2>` command** — compares two backups and shows file-level
  differences grouped by category: Added, Removed, Modified, and Unchanged.
- **`internal/diff` package** — `Compare()` function that flattens two manifests into
  canonical path maps and categorizes items by presence and SHA-256 hash comparison.
- **`internal/backup.ResolveBackupID()` shared helper** — validates backup IDs with
  path traversal prevention, replacing duplicated logic in `restore` command.

### Changed

- `config.ProfileConfig` now includes `Schedule *ScheduleConfig` field for persisting
  schedule state per profile.
- `cmd/restore.go` refactored to use shared `ResolveBackupID()` instead of inline
  BakDir + traversal guard + existence check. Behavior-preserving.
- `cmd/backup.go` — thin wire updated to call `presets.ResolveAll()` and
  `register.LoadYAMLAdapters()` for YAML integration.
- `cmd/restore.go` — supports `--override` flag.
- `internal/adapters/registry.go` — added `RegisterOrReplace()` for conflict
  resolution with YAML adapter overrides.

## [1.2.0] — 2026-06-07

### Added

- **Extracted action structs** — Core workflows (backup, restore, push, pull)
  moved to `internal/actions/` with injectable filesystem and config dependencies.
  Enables full unit-test coverage with mock implementations.
- **`internal/actions` package** — `BackupAction`, `RestoreAction`, `PushAction`,
  `PullAction` with `FileSystem` and `ConfigLoader` interfaces. Tests use
  `MockFileSystem` and `MockConfigLoader` for deterministic, isolated coverage.

### Changed

- `cmd/backup.go` — thin wire to `BackupAction`.
- `cmd/restore.go` — thin wire to `RestoreAction`.
- `cmd/push.go` — thin wire to `PushAction`.
- `cmd/pull.go` — thin wire to `PullAction`.

## [1.1.0] — 2026-06-06

### Added

- **QA stack** — Taskfile development workflow, golangci-lint integration,
  E2E test suite, fuzz testing, and benchmark framework.

## [1.0.0] — 2026-06-05

### Added

- **Stable release** — Production-grade CLI with 8 AI coding agent adapters,
  5 cloud backends, AES-256-GCM encryption, and machine profiles.
- All features from v0.1.0 through v0.3.0 stabilized and hardened.

## [0.3.0] — 2026-06-05

### Added

- **Encryption at rest** — AES-256-GCM encryption with Argon2id key derivation (64 MB RAM,
  3 iterations, 4 parallelism). Encrypted archives are prefixed with `BAK_ENC\x01` magic
  bytes for instant detection. Encryption is opt-in per profile.
- **`internal/crypto` package** — `Encrypt()`, `Decrypt()`, `IsEncrypted()`, `DeriveKey()`
  functions with full test coverage (round-trip, wrong password, magic byte integrity).
- **Password input strategy** — `crypto.GetPassword()` checks `BAK_ENCRYPTION_PASSWORD`
  env var first, falls back to interactive stdin prompt. Errors if no terminal and no
  env var (CI-safe).
- **Machine profiles** — `bak profile` commands:
  - `bak profile create <name> --provider <name> [--preset] [--adapters] [--categories] [--encrypt]`
  - `bak profile list` — table view of all configured profiles
  - `bak profile show <name>` — full profile details
  - `bak profile delete <name>` — remove a profile
- **Profile-scoped backups** — `bak backup --profile <name>` resolves the profile's
  preset, categories, and adapter list, overriding CLI flags. Works with `bak push`
  and `bak pull` for end-to-end encrypted cloud sync.
- **Profile-aware push/pull** — `bak push --profile <name>` and `bak pull --profile <name>`
  resolve the profile's encryption settings. Encrypted archives are transparently
  encrypted on push and decrypted on pull.
- **Config migration v0.2.0 → v0.3.0** — auto-detected on `Load()`, adds empty
  `profiles` map, bumps `schema_version` to `"0.3.0"`, writes `config.json.v020.bak`
  before overwriting. All existing providers preserved.

### Changed

- `config.Config` now includes `Profiles map[string]ProfileConfig` with fields:
  `Adapters`, `Categories`, `Preset`, `Provider`, and `Encryption` (with `Enabled`
  and optional `Password`, `Iterations`, `MemoryKiB`, `Parallelism`).
- `config.EncryptionConfig` adds `Enabled bool` field for explicit encryption opt-in.
- `cmd/backup.go` adds `--profile` flag that overrides `--preset` and `--adapter`
  when set. Profile preset/categories flow into `backup.Engine`.
- `cmd/push.go` adds `--profile` flag (default `"default"`); encrypts archive
  before push when profile has encryption enabled.
- `cmd/pull.go` adds `--profile` flag; detects encrypted archives via magic bytes
  and decrypts on the fly. Plaintext archives from v0.2.0 are handled transparently.
- `internal/manifest/manifest.go` adds `Encryption` struct (algorithm, KDF, salt,
  nonce, iterations, memory, parallelism) for encrypted backup auditability.

## [0.2.0] — 2026-06-05

### Added

- **Multi-agent backup** — `bak backup` now auto-detects 8 AI coding tools in priority order:
  Claude Code, Cursor, Codex, Windsurf, Kiro, KiloCode, pi.dev, and OpenCode.
  Each agent backs up its own config files, skills, commands, rules, and extensions.
- **Cloud provider abstraction** — `Provider` interface and `ProviderRegistry` pattern
  (`internal/cloud/provider.go`) decouples push/pull/list from any single backend.
- **New cloud providers**:
  - `github-repo` — GitHub repository Contents API (file-level push/pull)
  - `codeberg` — Codeberg API (Gitea-compatible, `CODEBERG_TOKEN` env support)
  - `gitea` — Self-hosted Gitea/Forgejo with configurable base URL (`GITEA_TOKEN` env)
  - `rclone` — Shells out to `rclone` binary; supports Google Drive, OneDrive, S3, etc.
- **`--provider` flag** on `push`, `pull`, `list`, and `login` commands:
  `bak push --provider codeberg`, `bak list --provider github-gist`
- **Per-provider token resolution** via `ResolveProviderToken()` — supports
  `GITHUB_TOKEN`, `CODEBERG_TOKEN`, `GITEA_TOKEN` env vars and nested config keys.
- **`bak login --provider`** — interactive GitHub login; other providers directed to
  `bak config set providers.<name>.token`.
- **Cloud listing** — `bak list --provider <name>` displays backups stored on the
  selected cloud backend with IDs, dates, hosts, and sizes.
- **Config schema migration v0.1.0 → v0.2.0** — auto-detected on `Load()`,
  writes `config.json.v010.bak` before migrating flat `github_token`/`gist_id`
  to nested `providers.github.token`/`providers.github.gist_id`.
- **7 new agent adapters** under `internal/adapters/` with full test coverage:
  `claudecode`, `cursor`, `codex`, `windsurf`, `kiro`, `kilocode`, `pidev`.
- **`register.All()`** wire-up function in `internal/adapters/register/` for
  priority-ordered adapter registration.

### Changed

- `cmd/backup.go` now uses `register.All(reg)` instead of manual adapter registration.
- `cmd/push.go` and `cmd/pull.go` use `ProviderRegistry` with `--provider` flag
  (default `github-gist`) instead of direct Gist calls.
- `cmd/login.go` accepts `--provider` flag; non-GitHub providers redirect to `bak config set`.
- `cmd/list.go` has `--provider` flag for cloud listing; defaults to local listing.
- `config.Config` now includes `SchemaVersion` and `Providers map[string]ProviderConfig`.
- `config.Get()`/`Set()` support nested keys (`providers.github.token`, etc.).
- Existing `GitHubToken`/`GistID` fields kept as compat shim; auto-migrated on Load.

## [0.1.0] — 2026-06-04

### Added

- **Backup with presets** (`quick`, `full`, `skills`) via `bak backup [--preset]` — scans and copies AI coding configuration files into `~/.bak/backups/<id>/`
- **Restore with mandatory dry-run** via `bak restore [--dry-run] [--force] <id>` — previews changes before applying; bare `bak restore` requires explicit `--force` without `--dry-run`
- **GitHub Gist cloud sync** via `bak push [id]` and `bak pull [id]` — push backups to private Gists, pull them to a new machine
- **Interactive TUI picker** (`bak pick`) — powered by [Bubble Tea](https://github.com/charmbracelet/bubbletea), select backup presets and categories interactively
- **Export as tar.gz** via `bak export <id> [--output path]` — portable archive for offline transfers
- **Git-backed safety** — auto-commit before and after restore operations; `bak undo` reverts via `git revert` (safe, non-destructive)
- **Secret detection and exclusion** — automatically detects patterns like `ghp_*`, `sk-*`, `sk-ant-*` and generates `.env.example` templates instead of backing up real secrets
- **Cross-platform path normalization** — native support for Windows (`\`), macOS, and Linux (`/`) path separators using canonical path comparison
- **Comprehensive CLI** with `bak backup`, `bak restore`, `bak list`, `bak push`, `bak pull`, `bak pick`, `bak export`, `bak login`, `bak undo`, `bak version`
- **Adapter architecture** — `adapters.Adapter` interface supports future AI coding tools (OpenCode v1, designed for Claude Code, Cursor, etc.)
- **Manifest system** — JSON manifest with SHA-256 integrity checksums for every backed-up file
- **Authentication** — `bak login` for interactive GitHub token setup, plus `GITHUB_TOKEN` env var and config file support
- **Version info** — `bak version` reports binary version, commit hash, and build date
- **`--verbose` flag** on all commands for diagnostic output
- **CI pipeline** — GoReleaser cross-platform build matrix (Linux, macOS, Windows × amd64, arm64)
- **Full test suite** with table-driven tests, >80% coverage target, and cross-platform path tests
