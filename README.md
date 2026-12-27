# bak

Safe, cross-OS (Linux, macOS, Windows) local history, instant undo, and encrypted migration bundles for AI coding agent configurations.

> **Status:** `v2.2.0` prepared on `main` (`v2.1.0` is GitHub Latest). Legacy Go v1 (`v1.4.1`, `v1.5.0-rc3`) is archived at git tag `archive/v1.5.0-rc3`.

mcp-name: io.github.danielxxomg/bak

![bak CLI and optional bak ui TUI illustrative showcase showing init dry-run, doctor warnings for cleanupPeriodDays and comma-separated hook matchers, fast snap, redacted diff, and two-phase restore confirmation](docs/showcase.png)

*Illustrative mockup using 100% synthetic data (no real paths, usernames, or tokens).*

## Install

```bash
# Rust / crates.io (all platforms)
cargo install bak-cli --locked

# Homebrew Cask (macOS / Linux)
brew tap danielxxomg/bak-cli https://github.com/danielxxomg/bak-cli-tap.git
brew install --cask bak

# Scoop (Windows)
scoop bucket add bak-cli https://github.com/danielxxomg/bak-cli-tap.git
scoop install bak-cli/bak

# Or build from source
cargo build -p bak-cli --release --locked
```

| Channel | Status | Details |
| --- | --- | --- |
| `crates.io` | Live (`2.0.0`) | All 5 crates (`bak-core`, `bak-cas`, `bak-os`, `bak-mcp`, `bak-cli`) |
| Homebrew (`danielxxomg/bak-cli-tap`) | Live (`2.0.0`) | `Casks/bak.rb` |
| Scoop (`danielxxomg/bak-cli-tap`) | Live (`2.0.0`) | `bucket/bak.json` |
| WinGet (`danielxxomg.bak`) | Pending | `microsoft/winget-pkgs#517600` (schema `1.28.0`) |
| Official MCP Registry | Live (`2.0.0`) | `io.github.danielxxomg/bak` (`server.json`, stdio `bak mcp`) |
| GitHub Releases | Live (`v2.0.0`) | 6 native targets with `checksums.txt` + Sigstore attestations |
| AUR (`bak-cli-bin`) | Blocked | Arch Linux AUR account registrations remain closed in 2026 |

Verify downloaded release archives from [GitHub Releases](https://github.com/danielxxomg/bak-cli/releases):

```bash
# Verify only the archive you downloaded (replace <VERSION> and <TARGET>.<ext>)
grep "bak-<VERSION>-<TARGET>.<ext>$" checksums.txt | sha256sum -c -
gh attestation verify bak-<VERSION>-<TARGET>.<ext> --owner danielxxomg
```

## Quickstart

If you built from source with `cargo build -p bak-cli --release --locked`, invoke `./target/release/bak` (or install onto `PATH` via `cargo install --path crates/bak-cli --locked`).

```bash
bak status
bak snap --if-changed
bak diff
bak restore --dry-run
bak undo --dry-run
bak doctor
```

All commands support `--json` (`schema_version: 1`; see [schemas/v1/README.md](schemas/v1/README.md)). See [docs/RELEASE.md](docs/RELEASE.md) for the Wave 1 release and packaging checklist.

## Core jobs

1. **Exact local history & undo:** Automatic snapshots for AI coding agent configs (`~/.claude`, `~/.codex`, `~/.config/opencode`, `~/.gemini`, `~/.agents`, and more) with two-phase restore (`confirm_token` + mandatory `pre-restore` snapshot).
2. **Portable migration bundles:** `age`-encrypted export/import bundles (`--plain-dir` allowed only when credentials are excluded and scanning finds no secrets).

## Credential safety

`include_credentials` is **OFF by default**, including automatic local snapshots of rotating OAuth/login files (`.credentials.json`, `auth.json`, `settings_cache.json`). Turning it on requires an explicit switch, exports require `--include-credentials` + `--confirm-credentials` + `age` encryption, and `bak mcp` always redacts credentials.

## Workspace layout

| Crate | Purpose |
| --- | --- |
| `crates/bak-core` | Pure domain, type-state guards, newtypes, and 3 port traits (zero I/O) |
| `crates/bak-cas` | Flat content-addressed store (`sha2` + `flate2/zlib-rs`), manifests, diff, scanner, `age` |
| `crates/bak-os` | Hardened cross-OS filesystem, locking, schedulers, `TestEnv` |
| `crates/bak-mcp` | Optional async stdio MCP server (`rmcp` + single-thread `tokio`) |
| `crates/bak-cli` | Synchronous `bak` CLI binary (`--json` v1 contract, `bak hook`, composition root) |

## Verify locally

```bash
cargo fmt --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --locked
cargo test --workspace --doc --locked
cargo build -p bak-cli --no-default-features --locked
```

## License

MIT — see [LICENSE](LICENSE).
