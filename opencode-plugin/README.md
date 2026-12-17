# Ibis Assistant — OpenCode plugin

OpenCode exposes sessions through its plugin API rather than a shell hook.
This directory contains two plain ESM plugins with no build step:

| File | Scope |
|---|---|
| `ibis-capture.js` | Minimal `session.idle` capture only. |
| `ibis-dynamics.js` | Full dynamics: recall injection, Ibis tool telemetry, capture, compaction continuity, and optional read-only permission auto-allow. |

**Install one, not both.** `ibis-dynamics.js` already captures on
`session.idle`; installing both plugins runs the capture twice. The CLI
deduplicates the digest, but there is no reason to pay for the extra process.

## Capture

`ibis-capture.js` listens for `session.idle`, fetches the session messages with
`client.session.messages`, and pipes the `{info, messages}` document to:

```sh
ibis memory capture --harness opencode --transcript - --session-id <id>
```

The Rust reader in `crates/ibis-search/src/memory/harness.rs` parses the
OpenCode export shape (`{info, messages:[{info, parts}]}`), redacts secrets, and
stores a bounded digest. The plugin contains no capture logic and fails open.

## Dynamics

`ibis-dynamics.js` is the full WQ-9 surface. Every part is independent and
fail-open: a missing CLI, a stopped daemon, a timeout, or a malformed response
never breaks the agent session.

### 1. Session recall injection

`experimental.chat.system.transform` runs the bounded team recall once per
session and appends it to `output.system`:

```sh
ibis memory session --format text --limit 5 --max-chars 2400 --workspace <directory>
```

- Team visibility is the CLI default; personal memories stay local-only.
- The appended block (header included) is capped by code points to
  `IBIS_OPENCODE_RECALL_CHARS` (default 2400, hard cap 8000).
- The plugin records the attempt before invoking the CLI, so a broken or slow
  CLI is not retried on every message. `session.idle` clears the marker for the
  next turn.
- The CLI must support `--workspace` / `--limit` / `--max-chars` (the current
  `ibis memory session` surface).

### 2. Ibis tool telemetry

`tool.execute.after` appends one content-free JSONL record per Ibis tool call
(tool name starts with `ibis_` or contains `ibis`) to:

```text
%LOCALAPPDATA%\ibis\opencode\events.jsonl
```

If `LOCALAPPDATA` is unset, the fallback is
`<temp>\ibis\opencode\events.jsonl`.

```json
{"ts":"2026-11-23T13:20:11.712Z","sessionID":"ses_...","tool":"ibis_memory_search","args_hash":"1b922e1385854d16","title":"ibis_memory_search","output_chars":17}
```

- `args_hash` is a truncated SHA-256 of a stable JSON encoding of the args.
- `title` is collapsed to one line and bounded to 160 characters.
- Raw tool output, memory content, queries, and secrets are never stored.
- Disable with `IBIS_OPENCODE_TELEMETRY=0`.

### 3. Session capture

The `event` hook handles `session.idle` exactly like `ibis-capture.js`:

```sh
ibis memory capture --harness opencode --transcript - --session-id <id>
```

The CLI owns capture, redaction, and digest deduplication, so repeated idle
events are idempotent. This is why only one of the two plugins should be
installed.

### 4. Compaction continuity

`experimental.session.compacting` appends a bounded team context block to
`output.context`:

```sh
ibis memory session --format text --limit 5 --max-chars 1600 --workspace <directory>
```

It never replaces the default compaction prompt; it only adds context. The
appended block is capped to 1600 characters.

### 5. Optional read-only permission auto-allow

Off by default. Set `IBIS_OPENCODE_AUTOALLOW_READONLY=1` to auto-allow a small
allowlist of read-only Ibis tools when OpenCode would otherwise ask:

`memory_search`, `load_session_context`, `get_rules`, `why_changed`,
`analyze_blast_radius`, `ask_project`, `memory_expand`, `memory_list`,
`memory_workstream_list`.

The hook only changes a permission whose status is `ask`; it never overrides
`deny`, and it does not match mutating tools such as `memory_delete`. It
recognizes `ibis_memory_search`, `ibis.memory_search`, `mcp__ibis__memory_search`,
and MCP `metadata.server` + `metadata.tool` forms.

## Install

Copy the plugin into the global OpenCode plugin directory:

```powershell
New-Item -ItemType Directory -Force "$HOME\.config\opencode\plugin" | Out-Null
Copy-Item .\opencode-plugin\ibis-dynamics.js "$HOME\.config\opencode\plugin\"
```

On Windows the global directory is `%USERPROFILE%\.config\opencode\plugin\`;
on Linux/macOS it is `~/.config/opencode/plugin/`.

Or reference the repo file from `opencode.jsonc`:

```jsonc
{
  "plugin": [
    "C:\\devsrc\\ibis-assistant\\opencode-plugin\\ibis-dynamics.js"
  ]
}
```

Make sure `ibis` is on `PATH`, or set `IBIS_BIN`. Start the Ibis daemon for
continuous consolidation; the plugin-only runtime still captures the digest,
and the daemon distills it later.

## Environment

| Variable | Default | Meaning |
|---|---|---|
| `IBIS_BIN` | `ibis` | CLI binary used by the plugin |
| `IBIS_OPENCODE_RECALL` | `1` | Enable system-prompt recall injection |
| `IBIS_OPENCODE_RECALL_CHARS` | `2400` | Recall block cap (clamped to 200–8000) |
| `IBIS_OPENCODE_TELEMETRY` | `1` | Enable the content-free JSONL telemetry |
| `IBIS_OPENCODE_AUTOALLOW_READONLY` | `0` | Opt-in read-only Ibis permission auto-allow |

`IBIS_DATA_DIR` and `IBIS_MCP_URL` are consumed by the CLI/runtime, not by this
plugin.

The plugin never prints to stdout (OpenCode owns it). Diagnostics are left to
the Ibis CLI/daemon logs; every hook swallows its own failures.

## Test

The self-contained smoke uses a temporary stub CLI and a fake OpenCode context:

```sh
node scripts/smoke-opencode-plugin.mjs
node scripts/smoke-plugin.mjs
```

The first covers recall-once, the telemetry shape, compaction, capture,
permission auto-allow, and fail-open behavior. The second also parses the
plugin with `node --check` and checks the hook names.

## Caveat

`experimental.*` hooks are unstable. Pin the OpenCode version and re-check the
hooks against `@opencode-ai/plugin` after upgrades (verified against `1.18.8`).
