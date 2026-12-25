# Security Policy

## Supported Versions

Security updates are provided for the active `bak` v2 pre-release line and the latest GA release. Legacy Go v1 (`v1.4.1` latest GA, `v1.5.0-rc3` archived at git tag `archive/v1.5.0-rc3`) receives no further feature or security updates.

| Version | Supported |
| --- | --- |
| `v2.0.0-alpha.3` (current Wave 1 pre-release) | Yes |
| `v1.4.1` (legacy Go v1, GitHub Latest until v2 GA) | Maintenance only (no active patches) |
| Older `v1.x` / `v2.0.0-alpha.1`–`alpha.2` | No |

## Reporting a Vulnerability

**Do not open a public issue for security vulnerabilities.**

### Private Disclosure

Report vulnerabilities privately through GitHub Security Advisories (`Security` → `Report a vulnerability` on [`danielxxomg/bak-cli`](https://github.com/danielxxomg/bak-cli)) or by emailing the maintainer at the address listed on the [GitHub profile](https://github.com/danielxxomg).

Please include:

1. A clear description of the vulnerability
2. Steps to reproduce (proof-of-concept if possible)
3. Affected version(s) and OS/platform
4. Potential impact

### What to Expect

- **Acknowledgment:** within 48 hours
- **Status update:** within 7 days of acknowledgment
- **Fix timeline:** depends on severity
  - **Critical** (data loss, credential leakage, arbitrary path write): patch within 24–72 hours
  - **High** (bypass of safety or policy invariants): patch within 7 days
  - **Medium/Low:** addressed in the next scheduled release

### Disclosure Policy

- Reporters are credited in release notes unless they request anonymity.
- A CVE is requested for critical vulnerabilities.
- Public disclosure is coordinated with the fix release.

## Security Architecture (`bak` v2)

`bak` v2 is a clean-slate Rust rewrite (`bak-core`, `bak-cas`, `bak-os`, `bak-mcp`, `bak-cli`) designed around fail-closed local safety, credential exclusion by default, and zero hidden network egress.

### Symlink Non-Dereference & Path Containment

- **Never follows symlinks on traversal:** filesystem operations in `bak-os` open with `O_NOFOLLOW` on Unix and check Win32 reparse points on Windows. Escaping symlinks and OS-shipped stock skill symlinks (for example `/usr/share/omarchy/default/agents/skills/*`) are skipped rather than dereferenced.
- **Canonical path validation:** relative paths are normalized and checked using case-folded containment keys (`CanonicalRelPath::case_fold_key`) so Windows/macOS case variants cannot bypass policy or root boundaries.
- **Unsafe symlink preservation:** restore refuses to dereference or overwrite through unsafe symlinks.

### Three-Tier Credential Policy (OFF by Default)

`include_credentials` defaults to **`false`**, including for automatic local snapshots and `bak undo`. Rotating OAuth/login files can break active agent sessions if rolled back or leaked.

- **Tier 0 (`AlwaysExcluded` — never captured, even when `include_credentials = true`):**
  - Omarchy account/credential stores (`.local/state/omarchy/agent-accounts/`, `.local/state/omarchy/agents/accounts/`, `.config/omarchy/credentials/`)
  - SSH private keys (`.ssh/id_*`) and TLS private keys (`*.pem`, `*.p12`, `*.pfx`)
  - macOS login keychain (`Library/Keychains/login.keychain-db`)
  - `bak` `age` private identities (`*.agekey`, `bak/v2/identity*`)
  - Browser secret stores (`Cookies`, `Login Data`, `logins.json`, `key4.db`, `key3.db`, `Web Data` under known browser directories)
- **Tier 1 (`CredentialFile` — skipped unless explicitly enabled):**
  - `.credentials.json`, `auth.json` and `auth.json.*` (including nested `plugins/*/auth.json`)
  - `oauth_creds.json`, `mcp-auth.json`, `mcp_oauth_tokens.json`, `plugin-secrets.json`, `settings_cache.json`, `google_accounts.json`, `account.json`, `credential-user-scope`, `.claude-*.json`
  - `.env` / `.env.*`, `opencode/secrets/`, and `mcp-oauth/` directories
- **Tier 2 (`DetectedSecret`):** content scanner matches secret patterns during export gating and MCP redaction.

### Double-Lock Encrypted Export (`age 0.13.0`)

- **Credential export requires three explicit locks:**
  1. `--include-credentials`
  2. `--confirm-credentials`
  3. Mandatory `age` encryption (`--recipient` or passphrase)
- **Hybrid post-quantum cryptography:** recipient-based encryption uses `age 0.13.0` native hybrid post-quantum `mlkem768x25519` (`age::pq::{Identity, Recipient}`), with `armor` and `legacy-decrypt` enabled (classic X25519 identities can still decrypt legacy archives; new recipient encryption is PQ-only).
- **No plaintext temp files & no argv passphrase:** passphrases are accepted only via `--passphrase-stdin` or echo-free interactive `--passphrase-prompt`, never as CLI arguments. Encryption streams without staging decrypted plaintext in temporary files.
- **`--plain-dir` restriction:** unencrypted directory export is allowed **only** when credentials are OFF and the secret scanner finds zero secrets.

### Bounded MCP Surface (`bak mcp`)

- `bak mcp` exposes an exact **6-tool** stdio surface (`bak_status`, `bak_list`, `bak_diff`, `bak_snap`, `bak_restore_preview`, `bak_restore`) over `rmcp` + a single-thread `tokio` runtime booted strictly inside `Command::Mcp`.
- `bak_export`, `bak_import`, `bak_config`, and `bak_schedule` are deliberately omitted to limit prompt-injection exfiltration and privilege escalation.
- Credential paths and secret-bearing diff entries are **always redacted** in MCP responses regardless of local `include_credentials`.
- `bak_restore` is disabled unless `--allow-restore` is explicitly passed and always requires a fresh `ctok_<16 hex>` confirmation token from `bak_restore_preview`.
- Synchronous CLI commands (including `bak hook`) never initialize `tokio`, and `--no-default-features` compiles `bak-cli` without `bak-mcp`, `rmcp`, or `tokio`.

### Two-Phase Restore & Undo

- Restore and import mutations use a two-phase flow: preview mints a one-time `confirm_token` (`ctok_<16 lowercase hex>`), and apply verifies the token and captures a `pre-restore` safety snapshot before modifying target files.
- `bak undo` targets the latest `pre-restore` safety snapshot so mistaken restores remain reversible.

### Config Isolation & Memory Safety

- **Read-only v2 config loading:** `bak/v2/config.toml` is loaded strictly read-only (never created or migrated on read). Legacy v1 `~/.config/bak/` is never mutated.
- **No unsafe code by default:** `unsafe_code = "forbid"` is set at the workspace level (`bak-core`, `bak-cas`, `bak-mcp`, `bak-cli`). Only `bak-os` overrides to `deny`, containing 15 scoped `#[expect(unsafe_code, reason = ...)]` blocks with `// SAFETY:` invariants inside the `#[cfg(windows)]` module of `crates/bak-os/src/fs.rs` (`ReplaceFileW` and Win32 process-token / protected user-SID-only DACL enforcement and verification).
- **Panic hygiene:** `unwrap_used`, `expect_used`, `panic`, `todo`, `unimplemented`, and `dbg_macro` are denied in production crates. Release builds use `panic = "unwind"` for clean temp-file and lock cleanup on drop.
- **Zero C/C++ build dependencies:** uses `sha2`, `flate2` with pure-Rust `zlib-rs`, `std::fs::File::{lock, try_lock}`, `walkdir`, and `globset`.

### Zero Telemetry & Supply-Chain Provenance

- **Zero telemetry / zero hidden egress:** `bak` makes no network requests, sends no analytics, and stores no cloud credentials. All backups and MCP traffic are strictly local (`stdio` for MCP).
- **SLSA build provenance:** release archives include SHA-256 `checksums.txt` and keyless Sigstore GitHub Artifact Attestations generated via `actions/attest`. Verify downloads with:

  ```bash
  sha256sum -c checksums.txt
  gh attestation verify bak-<VERSION>-<TARGET>.<ext> --owner danielxxomg
  ```

- **Pinned CI workflows:** all GitHub Actions in `.github/workflows/ci.yml` and `.github/workflows/release.yml` are pinned to full 40-char commit SHAs with least-privilege `permissions:` and `persist-credentials: false`. Write/OIDC/attestation scopes exist only on the isolated `publish` job.
- **Dependency policy (`deny.toml`):** `yanked = "deny"`, `wildcards = "deny"`, crates.io-only sources, explicit license allowlist, and bans on `blake3`, `zstd`/`zstd-sys`, `fs2`/`fs4`, and `secrecy` (with a single `wrappers = ["age-core"]` exception because `age 0.13.0` pulls `secrecy v0.10.3` transitively; no `bak-*` crate imports it).

## Known Limitations (`v2.0.0-alpha.3`)

- **Windows DACL enforcement and verification:** `crates/bak-os/src/fs.rs` now enforces and verifies protected user-SID-only DACLs (`SE_DACL_PROTECTED`, non-empty, non-inherited `ACCESS_ALLOWED_ACE` entries restricted to the current process user SID via `OpenProcessToken`/`GetTokenInformation` and `SetNamedSecurityInfoW`/`GetNamedSecurityInfoW`), surfaced by `bak status` and `bak doctor` through `inspect_private_dir_acl` (`user-sid-dacl` when verified, `dacl-present-unverified` when unprotected or overly broad, `unknown` when missing/unsupported/unreadable). Live Windows CI verification of this implementation runs on the next push to `main`.
- **Unsigned Wave 1 binaries:** Wave 1 binaries are unsigned (`$0` cost) and verified via `checksums.txt` and `gh attestation verify`. Paid macOS notarization and Windows Authenticode signing are Wave 2 triggers documented in [`docs/RELEASE.md`](docs/RELEASE.md).
- **Local storage at rest:** local CAS snapshots are compressed with gzip and protected by OS filesystem permissions, not encrypted at rest; rely on OS full-disk encryption for local confidentiality. Portable export bundles use `age` encryption.
