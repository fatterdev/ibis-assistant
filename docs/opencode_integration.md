# OpenCode integration — plugins and Ibis dynamics

**Status:** implemented (2026-11-23), verified against the locally installed
`@opencode-ai/plugin` **1.18.8** type definitions and the Ibis
`opencode-plugin/` surface. The dynamics plugin is
`opencode-plugin/ibis-dynamics.js`; install/usage notes are in
[`opencode-plugin/README.md`](../opencode-plugin/README.md).

OpenCode has no shell hook configuration. It exposes a **plugin API** (JS/TS)
with lifecycle hooks and an SDK client; Ibis already uses it for session
capture. This guide documents the available plugin surfaces, how to install a
plugin, and the `ibis-dynamics` plugin that exercises the WQ-9 dynamics in real
sessions.

## 1. What OpenCode supports

A plugin exports an async factory:

```js
export const IbisPlugin = async ({ client, project, directory, worktree, serverUrl, $ }) => ({
  event: async ({ event }) => {},
  "tool.execute.after": async (input, output) => {},
  // ...
});
```

`PluginInput` (from the installed types):

| Field | Meaning |
|---|---|
| `client` | OpenCode SDK client (`session.messages`, `session.list`, `app.log`, ...) |
| `project` | Current project metadata |
| `directory` | Session working directory |
| `worktree` | Project worktree root |
| `serverUrl` | Local OpenCode server URL |
| `$` | Bun shell helper |

The full `Hooks` surface in 1.18.8:

| Hook | Use |
|---|---|
| `event` | All server events, including `session.idle`, `message.updated`, `session.updated` |
| `config` | Mutate the effective OpenCode config at load |
| `tool` | Register custom tools (`tool({ description, args, execute })`) |
| `auth` / `provider` | Custom auth flows / provider model lists |
| `chat.message` | Inspect a new user message (parts available) |
| `chat.params` | Change temperature/topP/topK/maxOutputTokens/options |
| `chat.headers` | Add provider request headers |
| `permission.ask` | Decide `ask` / `deny` / `allow` for a permission request |
| `command.execute.before` | Inspect/replace command parts |
| `tool.execute.before` | Inspect/replace tool args |
| `tool.execute.after` | Observe tool title/output/metadata after execution |
| `shell.env` | Add environment variables for shell execution |
| `experimental.chat.system.transform` | Append to the system prompt |
| `experimental.chat.messages.transform` | Rewrite the message list |
| `experimental.session.compacting` | Add context / replace the compaction prompt |
| `experimental.compaction.autocontinue` | Skip the synthetic continue turn |
| `experimental.text.complete` | Post-process completed text |
| `experimental.provider.small_model` | Pick the small model |
| `tool.definition` | Rewrite a tool description/parameters |

`experimental.*` hooks are explicitly unstable: pin the OpenCode version and
re-test after upgrades. The stable hooks (`event`, `tool.execute.after`,
`tool.execute.before`, `chat.message`, `chat.params`, `permission.ask`) are the
safe foundation.

## 2. How to install a plugin

OpenCode loads plugins from these locations (highest priority first):

1. **Global directory:** `~/.config/opencode/plugin/*.js` (on Windows:
   `%USERPROFILE%\.config\opencode\plugin\`).
2. **Project directory:** `<repo>/.opencode/plugin/*.js`.
3. **Config `plugin` array:** `opencode.jsonc` → `"plugin": [ ... ]`, where an
   entry is a package name or a local path, optionally with options:
   `["@scope/plugin", { "option": true }]`.

For a local file, the simplest install is to copy the plugin into the global
directory:

```powershell
New-Item -ItemType Directory -Force "$HOME\.config\opencode\plugin" | Out-Null
Copy-Item .\opencode-plugin\ibis-dynamics.js "$HOME\.config\opencode\plugin\"
```

Or reference the repo file from `opencode.jsonc`:

```jsonc
{
  "plugin": [
    "C:\\devsrc\\ibis-assistant\\opencode-plugin\\ibis-dynamics.js"
  ]
}
```

The plugin imports `@opencode-ai/plugin` only for TypeScript types; a plain
`.js` plugin needs no runtime dependency. The installed `@opencode-ai/plugin`
version is `1.18.8`; keep it aligned with the OpenCode binary.

## 3. Current Ibis capture plugin

`opencode-plugin/ibis-capture.js` is the existing WQ-12 T0.3 surface:

- listens for `event.type === "session.idle"`;
- reads `event.properties.sessionID`;
- calls `client.session.messages({ path: { id } })`;
- serializes `{ info: { id }, messages }` and pipes it to
  `ibis memory capture --harness opencode --transcript - --session-id <id>`;
- fails open and never blocks the agent.

Install it the same way as any plugin. The Rust reader in
`crates/ibis-search/src/memory/harness.rs` normalizes the OpenCode export
shape, redacts secrets and writes a bounded digest.

`ibis-dynamics.js` (§4) already performs this capture, so install **either**
`ibis-capture.js` or `ibis-dynamics.js`, not both. The CLI deduplicates the
digest, but running both plugins doubles the capture process for no benefit.

## 4. `ibis-dynamics` plugin (implemented)

The plugin is `opencode-plugin/ibis-dynamics.js`. Its goal is to make the WQ-9
dynamics observable and useful in real OpenCode sessions, not only in synthetic
evals. It has four independent, fail-open parts plus an optional permission
hook.

### 4.1 Session-start recall injection

Hook: `experimental.chat.system.transform`.

- On the first message of a session, run
  `ibis memory session --format text --limit 5 --max-chars 2400 --workspace <directory>`.
- Append the bounded recall block to `output.system` (or leave it unchanged on
  failure).
- Track `sessionID` in a small in-memory `Set` so a session does not re-inject
  on every message; reset on `session.idle`/process restart. The attempt is
  recorded before the CLI runs, so a broken or slow CLI is not retried on every
  message.
- Cap the appended block (header included) by code points to
  `IBIS_OPENCODE_RECALL_CHARS` (default 2400, hard cap 8000).
- Only `team` visibility is injected (the CLI default); personal memories stay
  local-only.

This is the key usability path: the agent sees the durable rules/decisions
without having to remember to call `load_session_context`.

### 4.2 Ibis tool telemetry

Hook: `tool.execute.after`.

- When `input.tool` is an Ibis MCP tool (`ibis_memory_search`,
  `ibis_load_session_context`, `ibis_memory_expand`, ...), append one JSONL
  record to `%LOCALAPPDATA%\ibis\opencode\events.jsonl`:
  `{ ts, sessionID, tool, args_hash, title, output_chars }`.
- `args_hash` is a truncated SHA-256 of a stable JSON encoding of the args;
  `title` is collapsed to one line and bounded to 160 characters.
- Never store raw memory content, secrets or the full tool output.
- The first implementation omits the optional `duration_ms`; a later
  `tool.execute.before` timer can add it without changing the record shape.
- This is the data source for the shadow evaluation: which memories are
  retrieved, which tools the agent actually uses, and how often the agent
  reaches for Ibis memory.

### 4.3 Session capture

Hook: `event` (`session.idle`), same as the existing capture plugin. Keep it
separate from the telemetry path; a capture failure never affects telemetry and
vice versa. The dynamics plugin already performs this capture, so install
either `ibis-capture.js` or `ibis-dynamics.js`, not both. The CLI deduplicates
repeated idle captures.

### 4.4 Compaction continuity

Hook: `experimental.session.compacting`.

- Append a short Ibis context block to `output.context` (top rules, decisions,
  constraints; `--limit 5 --max-chars 1600`).
- The appended block (header included) is capped to 1600 characters.
- Do not replace the default compaction prompt; only add context.
- Fail open if the CLI/daemon is unavailable.

### 4.5 Optional: permission auto-allow

Hook: `permission.ask`.

- Optionally auto-allow only **read-only** Ibis tools (`memory_search`,
  `load_session_context`, `get_rules`, `why_changed`, `analyze_blast_radius`,
  `ask_project`, `memory_expand`, `memory_list`, `memory_workstream_list`).
- Only a permission whose status is `ask` is changed; `deny` is never
  overridden, and mutating tools are left alone.
- This is a convenience, not required for dynamics; leave it opt-in
  (`IBIS_OPENCODE_AUTOALLOW_READONLY=1`).

## 5. Configuration and environment

| Variable | Default | Meaning |
|---|---|---|
| `IBIS_BIN` | `ibis` | CLI binary used by the plugin |
| `IBIS_DATA_DIR` | platform plugin data dir | Must match the runtime/daemon data dir |
| `IBIS_MCP_URL` | unset | Optional explicit MCP endpoint; otherwise the CLI discovers the daemon/plugin bridge |
| `IBIS_OPENCODE_RECALL` | `1` | Enable system-prompt recall injection |
| `IBIS_OPENCODE_RECALL_CHARS` | `2400` | Recall block cap (clamped to 200–8000) |
| `IBIS_OPENCODE_TELEMETRY` | `1` | Enable the JSONL telemetry |
| `IBIS_OPENCODE_AUTOALLOW_READONLY` | `0` | Opt-in read-only permission auto-allow |

The plugin itself reads only `IBIS_BIN`, `IBIS_OPENCODE_RECALL`,
`IBIS_OPENCODE_RECALL_CHARS`, `IBIS_OPENCODE_TELEMETRY` and
`IBIS_OPENCODE_AUTOALLOW_READONLY`. `IBIS_DATA_DIR` and `IBIS_MCP_URL` are
consumed by the CLI/runtime, not by the plugin.

The plugin never prints to stdout (OpenCode owns it) and never throws out of a
hook; failures are swallowed so a missing CLI or daemon cannot break the
session. Use the Ibis CLI/daemon logs for diagnostics.

## 6. Testing a plugin

Before a live test, run the offline checks (no daemon, network or services):

```sh
node --check opencode-plugin/ibis-dynamics.js
node scripts/smoke-opencode-plugin.mjs
node scripts/smoke-plugin.mjs
```

1. Start the Ibis daemon (`ibis run`) or let the plugin-only bridge run.
2. Start OpenCode in a repo; the plugin is loaded at startup.
3. Ask a question that should use project memory; check that the system prompt
   contains the Ibis recall block (OpenCode logs / debug view).
4. Run an Ibis tool from the agent; check
   `%LOCALAPPDATA%\ibis\opencode\events.jsonl`.
5. End the session; check `ibis memory list` / `ibis memory session` for the
   captured digest.
6. Upgrade OpenCode: re-check `experimental.*` hooks against
   `@opencode-ai/plugin` types.

## 7. Shadow and usability metrics

The WQ-9 shadow window should measure both the engine and the human experience:

| Metric | Source |
|---|---|
| Recall injected (sessions / chars / memory ids) | system prompt / OpenCode logs (the plugin does not persist recall content) |
| Ibis tool calls per session | plugin telemetry |
| Memory retrieved but not used (proxy) | telemetry + transcript review |
| User rating / thumbs | OpenCode UI or a short weekly survey |
| Latency added by recall/tool calls | plugin timestamps + `ibis` logs |
| Token usage / savings | OpenCode session usage + Ibis token budget |
| Amnesia / decay regret | WQ-9 eval + `ibis eval dynamics` |
| Task success / rework | user observation + session review |

The 2-week shadow is not only a ranking check: it is the period in which the
user and the agents actually use the recalled memory. A green eval with no
real usage is not a pass; a small ranking change with clear user value is worth
investigating.

## 8. Limits

- The plugin API is versioned; `experimental.*` hooks can change. Pin
  OpenCode and keep the plugin dependency aligned.
- The plugin is a **consumer** of Ibis memory; it never writes typed memory
  directly except through the existing capture CLI.
- Personal memories stay `local_only`; the recall block is team-scoped.
- Telemetry is local, bounded and content-free; opt out with
  `IBIS_OPENCODE_TELEMETRY=0`.
- `session.idle` clears the recall marker, so a later turn in the same session
  can inject a fresh block; the CLI attempt is still at most once per turn.
- Recall requires an `ibis` CLI that supports `--workspace`, `--limit` and
  `--max-chars`; an older CLI fails open with no recall block.
- The optional permission auto-allow only recognizes Ibis tool-name spellings
  (`ibis_*`, `ibis.*`, `mcp__ibis__*`) and MCP `metadata.server`; an
  unrecognized permission shape is left as `ask`.
