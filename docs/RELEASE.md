# Release Guide (`bak` v2)

Wave 1 uses a **`$0` native 6-target GitHub Actions matrix** ([`.github/workflows/release.yml`](../.github/workflows/release.yml)) with **SHA-256 `checksums.txt`** and **GitHub Artifact Attestations (Sigstore keyless provenance)** instead of paid Apple/Windows code-signing certificates.

We intentionally use a 3-job workflow (`resolve` -> `build` -> `publish`) rather than `cargo-dist` so that `contents: write`, `id-token: write`, and `attestations: write` exist **only** on the `publish` job (no checkout, no `cargo`, and no third-party release action).

## Archive Layout & Verification

Each release builds 6 native archives rooted at `bak-<VERSION>-<TARGET>/` containing `bak` (or `bak.exe`), `LICENSE`, `README.md`, `server.json`, and `schemas/v1/`:

| Target | Archive | Runner |
| --- | --- | --- |
| `x86_64-unknown-linux-gnu` | `bak-<VERSION>-x86_64-unknown-linux-gnu.tar.gz` | `ubuntu-latest` |
| `aarch64-unknown-linux-gnu` | `bak-<VERSION>-aarch64-unknown-linux-gnu.tar.gz` | `ubuntu-24.04-arm` |
| `x86_64-apple-darwin` | `bak-<VERSION>-x86_64-apple-darwin.tar.gz` | `macos-15-intel` |
| `aarch64-apple-darwin` | `bak-<VERSION>-aarch64-apple-darwin.tar.gz` | `macos-latest` |
| `x86_64-pc-windows-msvc` | `bak-<VERSION>-x86_64-pc-windows-msvc.zip` | `windows-latest` |
| `aarch64-pc-windows-msvc` | `bak-<VERSION>-aarch64-pc-windows-msvc.zip` | `windows-11-arm` |

Verify downloaded artifacts:

```bash
sha256sum -c checksums.txt
gh attestation verify bak-<VERSION>-<TARGET>.<ext> --owner danielxxomg
```

**Unsigned binary note (Wave 1):**

- **macOS:** Prefer Homebrew; for direct downloads, clear quarantine once with `xattr -d com.apple.quarantine ./bak`.
- **Windows:** Prefer WinGet or Scoop; for direct downloads, run `Unblock-File .\bak.exe`.

## Aqua & Mise (Zero Extra Infra)

Both tools consume our predictable GitHub Release archive names and `checksums.txt` directly:

### `aqua.yaml`

```yaml
packages:
  - name: danielxxomg/bak-cli@v2.0.0-alpha.1
```

Registry entry fields (when contributing to `aquaproj/aqua-registry`):

```yaml
packages:
  - type: github_release
    repo_owner: danielxxomg
    repo_name: bak-cli
    asset: bak-{{trimV .Version}}-{{.Arch}}-{{.OS}}.{{.Format}}
    format: tar.gz
    replacements:
      amd64: x86_64
      arm64: aarch64
      linux: unknown-linux-gnu
      darwin: apple-darwin
      windows: pc-windows-msvc
    overrides:
      - goos: windows
        format: zip
    files:
      - name: bak
        src: bak-{{trimV .Version}}-{{.Arch}}-{{.OS}}/bak
    checksum:
      type: github_release
      asset: checksums.txt
      algorithm: sha256
```

### `mise`

```bash
mise use -g "ubi:danielxxomg/bak-cli[exe=bak,matching=x86_64-unknown-linux-gnu]"@v2.0.0-alpha.1
```

## Wave 1 Release Checklist

1. **Contract freeze (`v2.0.0-alpha.1`):**
   - Confirm 3-OS CI (`.github/workflows/ci.yml`) is green including `--no-default-features` and `bak-core` dependency firewall.
   - Complete a live restore drill on **copied** config fixtures (never touch real user `$HOME` or `~/.config/bak/` in tests).
   - Freeze `schemas/v1/*.schema.json` and golden fixtures in `schemas/v1/fixtures/`.
2. **Tag and draft release:**
   - Bump `[workspace.package].version` in `Cargo.toml` and `version` / `packages[0].version` in `server.json`.
   - Push tag `vX.Y.Z[-alpha.N]`; `.github/workflows/release.yml` validates the tag matches `Cargo.toml`, builds all 6 native targets, generates `checksums.txt`, attaches Sigstore provenance, and creates a **draft** release (auto-marking `-alpha`/`-beta`/`-rc` as `prerelease`).
   - Verify all 6 archives, `checksums.txt`, and `gh attestation verify` before publishing the draft.
3. **SHA-pin all GitHub Actions (before `v2.0.0` GA):**
   - Pin every `uses:` entry in `.github/workflows/ci.yml` and `.github/workflows/release.yml` (`actions/checkout`, `actions/upload-artifact`, `actions/download-artifact`, `actions/attest-build-provenance`, `dtolnay/rust-toolchain`) to full 40-char commit SHAs with version comments.
   - Evaluate migrating `actions/attest-build-provenance@v3` to `actions/attest@v4` during SHA pinning.
4. **AUR (`bak-cli-bin` — note `bak-bin` is already taken on AUR):**
   - Copy `packaging/aur/PKGBUILD.in` to the AUR repo as `PKGBUILD`, substitute `__VERSION__`, and run:
     ```bash
     updpkgsums
     makepkg --printsrcinfo > .SRCINFO
     namcap PKGBUILD
     makepkg -f && namcap *.pkg.tar.zst
     ```
   - Verify zero `sudo` usage and commit both `PKGBUILD` and `.SRCINFO`.
5. **WinGet (`danielxxomg.bak`):**
   - Render `packaging/winget/danielxxomg.bak.yaml.in` with `__VERSION__` and **uppercase** 64-hex SHA-256 digests from `checksums.txt`.
   - Split into the 3-file format required by `microsoft/winget-pkgs` (`*.version.yaml`, `*.installer.yaml`, `*.locale.en-US.yaml`), or generate with `wingetcreate`, and run `winget validate --manifest .`.
6. **Homebrew & Scoop (plus `crates.io`):**
   - **Keep `danielxxomg/bak-cli-tap` pinned to `1.4.1` until v2 GA is validated.**
   - Render `packaging/homebrew/bak.rb.in` or update **`Casks/bak.rb`** in `danielxxomg/bak-cli-tap` (which ships a Cask, not `Formula/bak.rb`).
   - Render `packaging/scoop/bak.json.in` into `bucket/bak.json` and run `scoop checkver` / JSON validation.
   - Verify `crates.io` package names and publish in DAG order (`bak-core`, `bak-cas`, `bak-os`, `bak-mcp`, `bak-cli`) if publishing crates.
7. **Official MCP Registry (`server.json`):**
   - Confirm `README.md` contains visible `mcp-name: io.github.danielxxomg/bak` text (not an HTML comment).
   - Replace placeholder version and remove draft `_meta` notes in `server.json`.
   - Run `mcp-publisher validate` against the live schema, then publish.
8. **Companion: `omarchy-bak-plugin`:**
   - Only after AUR `bak-cli-bin` is live (so README uses `omarchy pkg aur add bak-cli-bin`, zero `curl | sh`, zero unpinned git install).
   - Pure QML + `manifest.json` + `LICENSE` + `README.md` (with `"No sudo or pkexec is required."` and uninstall steps) + root `preview.gif`.
   - Zero bundled binaries, zero symlinks, and **never** commit `AGENTS.md`, `CLAUDE.md`, `.claude/`, `.codex/`, or `.agents/`.
9. **Companion: `bak-vscode`:**
   - Build single `.vsix` against frozen `schemas/v1/` fixtures.
   - Publish to Open VSX and VS Code Marketplace.
   - Confirm workspace `.vscode/settings.json` cannot enable `include_credentials`.
10. **Wave 2 paid signing triggers:**
    - Trigger macOS signing only after Wave 1 adoption justifies **$99/yr Apple Developer Program** (`codesign --options runtime` + `xcrun notarytool` on macOS runner).
    - Trigger Windows signing only after adoption justifies **Azure Artifact Signing ($9.99/mo Basic; US/CA-only for individuals)** or an OV/EV certificate outside US/CA.

## Runner Fallback Notes

- **`ubuntu-24.04-arm`:** Standard free ARM64 runner for public repositories. On restricted/private plans, switch to `ubuntu-latest` and cross-compile with `cargo-zigbuild` (`cargo zigbuild --release --locked -p bak-cli --target aarch64-unknown-linux-gnu`).
- **`macos-15-intel`:** Intel macOS 15 runner (do not revert to retired `macos-13`). If unavailable, build on `macos-latest` with `rustup target add x86_64-apple-darwin`.
- **`windows-11-arm`:** Native Windows ARM64 runner. If unavailable, cross-compile on `windows-latest` with `rustup target add aarch64-pc-windows-msvc` and the MSVC ARM64 build tools component.
