# `bak` Wire Contract v1 (`schemas/v1/`)

Draft 2020-12 JSON Schemas defining the single `schema_version: 1` contract shared by `bak-cli` (`--json`), `bak-mcp` (`outputSchema` / `structuredContent`), `omarchy-bak-plugin`, and `bak-vscode`.

All command schemas compose [`envelope.schema.json`](envelope.schema.json) at the top level and expose a self-contained `#/$defs/data` subschema for MCP `outputSchema` reuse. Golden fixtures live in [`fixtures/`](fixtures/).

## Command → Schema → Exit Codes → MCP Tool Parity

| CLI Command | Schema | Payload (`#/$defs/data`) | Exit Codes | MCP Tool (`openWorldHint: false`) | Notes |
|---|---|---|---|---|---|
| *(all `--json`)* | [`envelope.schema.json`](envelope.schema.json) | — | `0`–`5` | — | Base `{schema_version: 1, ok, command, data, warnings, error}` envelope |
| *(all errors)* | [`error.schema.json`](error.schema.json) | — | `1`, `2`, `3`, `4`, `5` | Structured error | Canonical 11 error codes; exit mapping in `$comment` |
| `bak status --json` | [`status.schema.json`](status.schema.json) | `status.schema.json#/$defs/data` | `0`, `1`, `5` | `bak_status` (`readOnlyHint: true`) | Includes `security.include_credentials`, `store_mode`, `scheduler.stale` |
| `bak snap --json` | [`snap.schema.json`](snap.schema.json) | `snap.schema.json#/$defs/data` | `0`, `1`, `2`, `5` | `bak_snap` (`idempotentHint: true`) | MCP always uses `--if-changed`; `created: false` exits `0` |
| `bak list --json` | [`list.schema.json`](list.schema.json) | `list.schema.json#/$defs/data` | `0`, `1`, `2`, `5` | `bak_list` (`readOnlyHint: true`) | CLI `limit` `1..200`; MCP caps `limit` at `50` |
| `bak diff --json` | [`diff.schema.json`](diff.schema.json) | `diff.schema.json#/$defs/data` | `0`, `1`, `2`, `4`, `5` | `bak_diff` (`readOnlyHint: true`) | Zero raw secrets in `--json`/MCP; `--show-secrets` is TTY-only (exit `4`) |
| `bak restore --dry-run --json` | [`restore.schema.json`](restore.schema.json) | `restore.schema.json#/$defs/data` | `0`, `1`, `2`, `4`, `5` | `bak_restore_preview` (`readOnlyHint: true`) | `phase: "preview"`, emits 15m TTL `confirm_token` |
| `bak restore --confirm-token <tok> --json` | [`restore.schema.json`](restore.schema.json) | `restore.schema.json#/$defs/data` | `0`, `1`, `2`, `3`, `4`, `5` | `bak_restore` (`destructiveHint: true`) | Disabled in MCP unless `--allow-restore`; creates mandatory `pre-restore` snapshot |
| `bak undo --json` | [`restore.schema.json`](restore.schema.json) | `restore.schema.json#/$defs/data` | `0`, `1`, `2`, `3`, `4`, `5` | — | Uses same two-phase `preview`/`applied` contract (`command: "undo"`) |
| `bak doctor --json` | [`doctor.schema.json`](doctor.schema.json) | `doctor.schema.json#/$defs/data` | `0`, `1`, `5` | — | Read-only checks, `v1_detected_read_only`, `omarchy_exclusions`, `broken_symlinks` |
| `bak init --json` | [`init.schema.json`](init.schema.json) | `init.schema.json#/$defs/data` | `0`, `1`, `2`, `5` | **Omitted** | Non-destructive onboarding wizard (`--dry-run` / `--yes`) |
| `bak export --json` | [`export.schema.json`](export.schema.json) | `export.schema.json#/$defs/data` | `0`, `1`, `2`, `4`, `5` | **Omitted (IDPI guard)** | Double-locked credentials + mandatory `age` encryption |
| `bak import --json` | [`import.schema.json`](import.schema.json) | `restore.schema.json#/$defs/data` | `0`, `1`, `2`, `3`, `4`, `5` | **Omitted (IDPI guard)** | Rejects credential entries unless `--include-credentials` passed |
| `bak schedule --json` | [`schedule.schema.json`](schedule.schema.json) | `schedule.schema.json#/$defs/data` | `0`, `1`, `2`, `5` | **Omitted (persistence guard)** | Native OS schedulers (`systemd-user`, `launchd`, `task-scheduler`) |
| `bak hook` | [`hook.schema.json`](hook.schema.json) | `hook.schema.json#/$defs/data` | `0`, `2` | **Omitted** | Sync `<20 ms`; event hooks emit `{decision, reason?}` directly; exit `2` only with `--fail-closed` |
| `bak config --json` | [`config.schema.json`](config.schema.json) | `config.schema.json#/$defs/data` | `0`, `1`, `2`, `4`, `5` | **Omitted (policy guard)** | Prevents agents from enabling `include_credentials` |

## Exit Code Summary

| Exit | Meaning | Canonical Error Codes |
|---|---|---|
| `0` | Success (incl. `--if-changed` no-op and hook allow) | — |
| `1` | Unexpected / I/O / CAS / lock / unsupported | `IO_ERROR`, `CAS_CORRUPT`, `LOCK_BUSY`, `UNSUPPORTED_OPERATION` |
| `2` | Usage / validation OR `bak hook --fail-closed` block | `VALIDATION_ERROR` |
| `3` | Drift conflict or expired/mismatched `confirm_token` | `DRIFT_CONFLICT`, `TOKEN_EXPIRED` |
| `4` | Security / credential / encryption / scan block | `CREDENTIAL_POLICY_BLOCKED`, `ENCRYPTION_REQUIRED`, `SCAN_FOUND_SECRETS` |
| `5` | Environment or native scheduler unavailable | `ENV_MISSING` |

## Golden Fixtures (`fixtures/`)

- `envelope.json` — error envelope (`ok: false`, `DRIFT_CONFLICT`)
- `error.json` — standalone `error.schema.json` object
- `status.json` — `bak status --json` (`state: "drifted"`, `include_credentials: false`)
- `snap.json` — `bak snap --json` (`created: true`, `reason: "hook"`)
- `list.json` — `bak list --json` (bounded page with `next_cursor`)
- `diff.json` — `bak diff --json` (covering `modified`, `added`, `removed`, `type_changed`, `skipped_credential`, `unchanged`, zero secrets)
- `restore.json` — `bak restore --confirm-token ... --json` (`phase: "applied"`)
- `restore-preview.json` — `bak restore --dry-run --json` (`phase: "preview"`)
- `undo.json` — `bak undo --confirm-token ... --json` (`command: "undo"`, `phase: "applied"`)
- `doctor.json` — `bak doctor --json` (Omarchy exclusions, read-only v1 flag, broken symlink report)
