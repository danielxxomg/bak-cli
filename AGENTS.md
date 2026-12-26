# AGENTS.md — bak v2 Engineering Rules

## Identity & Scope
- **Binary:** `bak` (Rust `1.100+`, Edition `2024`, `resolver = "3"`).
- **Two core jobs:**
  1. Automatic exact local history + diff/undo for AI coding agent configs across Linux, macOS, and Windows.
  2. Portable `age`-encrypted export/import bundles for moving to a new machine.
- **Credential opt-in switch (`include_credentials`):** OFF by default. Rotating OAuth/login files (`.credentials.json`, `auth.json`, `settings_cache.json`, `omarchy agent account`) are excluded even from automatic local snapshots and `bak undo` unless explicitly enabled. Exports with credentials enabled require `--include-credentials`, `--confirm-credentials`, and mandatory `age` encryption (`--plain-dir` is permitted only when credentials are OFF and scanning finds zero secrets). `bak mcp` always redacts credentials.
- **Legacy v1:** Preserved at git tag `archive/v1.5.0-rc3`. Do not copy v1 patterns back in.

## Clean Architecture Boundaries (strict DAG)
```text
bak-cli (bin `bak`, sync `fn main`, feature `mcp` default-on)
  ├── bak-cas  (flat sha2/gzip CAS, manifest JSON/JSONL, diff, scanner, age PQ)
  ├── bak-os   (OsFs, ACLs, File::try_lock, 3 OS schedulers, TestEnv)
  ├── bak-mcp  (rmcp + single-thread tokio ONLY inside `bak mcp`)
  └── bak-core (pure domain, type-states, newtypes, zero I/O)
```
- `bak-core` MUST NOT depend on `std::fs`, `std::env`, `std::process`, `tokio`, `rmcp`, `clap`, `serde_json`, `age`, `rustix`, or `windows-sys`.
- Keep only **3 domain trait seams** in `bak-core`: `SafeFs`, `Scheduler`, and `BundleCipher`. The sole 4th trait is the `BakService` adapter boundary in `bak-mcp` (implemented by `bak-cli` so `bak-mcp` stays free of `bak-cas`/`bak-os`). Do not add single-implementation traits.
- `tokio` MUST NOT boot outside `Command::Mcp`; `bak hook` remains 100% synchronous (`<20 ms`).
- Config loading MUST be strictly read-only (never migrate or write on read). Use `bak/v2/config.toml`; never mutate v1 `~/.config/bak/`.

## Rust Standards
- `unsafe_code = "forbid"` in `bak-core`, `bak-cas`, `bak-mcp`, and `bak-cli`. Only `bak-os` overrides to `deny`, using scoped `#[expect(unsafe_code, reason = "...")]` with `// SAFETY:` invariants.
- No `unwrap()`, `expect()`, or `panic!` in production code (tests exempt via `clippy.toml`).
- Use `#[expect(clippy::..., reason = "...")]`, never bare `#[allow(...)]`.
- Enable `missing_docs = "deny"` on all crates; document `# Errors` and `# Safety`.
- Use `thiserror` v2 in library crates and `CliError` in `bak-cli` (no `anyhow` dependency).
- Error messages start lowercase, include operation context, and never contain secrets, tokens, or raw usernames/home paths.
- Keep `tracing` output on `stderr` only so `--json` and MCP stdio remain clean.
- Release profile uses `panic = "unwind"` for clean temp-file/lock drop cleanup.

## Cross-OS & Security Invariants
- Never dereference symlinks on traversal (`O_NOFOLLOW` / Win32 reparse checks). On Windows imports, never require admin/Developer Mode symlinks (copy or prompt explicitly).
- Skip `/usr/share/omarchy/default/agents/skills/*` symlinks, volatile DBs/caches (`antigravity-cli` runtime dirs, `opencode.db`), and debounce volatile JSON (`.claude.json`, `900s`).
- Always check nested auth files (e.g. `plugins/*/auth.json`).
- Handle Windows `FILE_SHARE_DELETE`, `ReplaceFileW` retry, and case-folded containment keys.
- Prefer zero C/C++ build dependencies: `sha2` (not `blake3`), `flate2` + `zlib-rs` (not `zstd-sys`), `std::fs::File::{lock, try_lock}` (not `fs4`/`fs2`), `walkdir 3` + `globset` (not `ignore`).

## Testing & Isolation
- NEVER touch real user `HOME`, `XDG_CONFIG_HOME`, `APPDATA`, or `~/.config/bak/` in tests.
- NEVER call `std::env::set_var` in unit/integration tests; inject paths via `TestEnv` (`TempDir`).
- Target `>=80%` overall line coverage (`bak-core >=95%`, `bak-cas >=85%`, `bak-os >=80%`).
- Use `proptest` for path traversal, slug validation, and CAS byte-exact round-trips; `insta` for `wire/v1` JSON contracts.

## Commits & Companion Repos
- Conventional Commits (`feat:`, `fix:`, `test:`, `chore:`, `docs:`), atomic ~150-400 changed lines, tests and docs alongside code.
- Never include AI attribution (`Co-Authored-By`).
- Never place `AGENTS.md`, `CLAUDE.md`, `.claude/`, `.codex/`, or `.agents/` inside `omarchy-bak-plugin`.
- Use the local `bak-ecosystem` operator skill (`/home/danielxxomg/.gemini/antigravity-cli/skills/bak-ecosystem/SKILL.md`, when present) for PR-first workflow, CodeRabbit gates, and companion/channel rules; the mandatory policy for all contributors is summarized directly below.
- Always open a PR from a feature branch (never push directly to `main`), and require explicit per-channel user confirmation before publishing to any external registry or store.
