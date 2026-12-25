# bak (v2 rewrite in progress)

Safe, cross-OS (Linux, macOS, Windows) local history, instant undo, and encrypted migration bundles for AI coding agent configurations.

> **Status:** `v2.0.0-alpha.3` published pre-release (`crates.io` and Official MCP Registry live; `v1.4.1` remains GitHub Latest until `v2.0.0` GA). Legacy Go v1 (`v1.4.1` latest, `v1.5.0-rc3` HEAD) is archived at git tag `archive/v1.5.0-rc3`.

mcp-name: io.github.danielxxomg/bak

## Quickstart

```bash
# Install the published pre-release from crates.io
cargo install bak-cli --version 2.0.0-alpha.3 --locked

# Or build from source
cargo build -p bak-cli --release --locked
./target/release/bak status
./target/release/bak snap --if-changed
./target/release/bak diff
./target/release/bak restore --dry-run
./target/release/bak undo --dry-run
./target/release/bak doctor
```

> **Note:** AUR `bak-cli-bin` publication is currently blocked because Arch Linux AUR account registrations remain closed (2026).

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
