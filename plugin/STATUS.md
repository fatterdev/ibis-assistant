# Ibis Assistant — plugin STATUS

Readiness and memory-topology notes for agents and humans. **No MCP login** is required for this package.

## Memory topology: daemon primary, plugin fallback

| Topology | What you get | Limits |
|---|---|---|
| **Daemon + attach** (recommended) | Continuous consolidation loop, memory shared across IDEs, one owner | Start the daemon once (`ibis run`, `ibis serve --team`, or `ibis start`) |
| **Plugin-only** (spawn) | Tools, deterministic capture, one bounded distillation at session end, **loopback recall/capture bridge** (`mcp-bridge-<pid>.json`, bearer token) | No continuous loop; no memory sharing across IDE children |

- Plugin-only recall/capture (WQ-12 F2): the child publishes `mcp-bridge-<pid>.json` in the plugin data dir and serves a loopback Streamable HTTP MCP bridge with a per-process bearer token. `ibis memory session` and `ibis hook <harness>` discover it after the daemon probe, so both work without a daemon; a stale record is skipped. Opt-out: `IBIS_PLUGIN_BRIDGE=0`.
- The daemon is the single owner of the continuous loop (`ai.consolidation.enabled`). Client surfaces never start it.
- After a successful `capture_session_delta`, a plugin child checks the configured loopback daemon port (default `127.0.0.1:3030`):
  - **daemon reachable** → the child does nothing; the daemon keeps ownership;
  - **no daemon** → the child runs one background bounded pass: `max_items=5`, 180 s budget, the WQ-10 `consolidation` duty lease with epoch fencing, fail-open.
- A held lease (daemon or another plugin child) means no pass; an expired lease is taken over with a new epoch. A lost lease stops the pass at the next item boundary.
- A failed or held lease never breaks capture or the plugin: the tool response is already written and every fallback error is logged only.
- Rollback: `ai.consolidation.enabled=false` disables both the daemon loop and the fallback; `memory.capture.mode=off` disables capture.

To share memory between Cursor / VS Code / Copilot, run the daemon and attach:
`IBIS_MCP_URL=http://127.0.0.1:3030/mcp` (or the `http` variant of `mcp.json`).

## Automations

`nightly-ingest` and `weekly-consolidate` are agent prompts over the same MCP
tools; they capture and distill, they are not report-only.

- Safe auto-apply: `memory_consolidate` (same-kind dedupe/merge at the configured
  `ai.consolidation.safe_merge_similarity`, default 0.90; the daemon loop keeps
  `dup_similarity_min` at 0.80, noise decay, no hard delete),
  `memory_promote` for pending rows that already pass the evidence/confidence
  gate, `memory_review(action=archive)` for clearly-noise pending rows.
- Human confirmation is required before supersede/delete of a team typed memory
  and before accepting a pending row below the bar. No
  `memory_review(action=accept)` bypass, no hard delete.
- Reports: new `decision`/`fix`/`rule`/`constraint`/`gotcha`, proposed/pending
  rows, merged duplicates, archived noise (nightly); kept/updated/deleted per
  kind and the highest-impact missing memory (weekly).
- Personal memories stay local-only; no personal content in team rows, cloud
  prompts or reports. Details: [docs/memory_layer.md](../docs/memory_layer.md),
  [docs/ide-integrations.md](../docs/ide-integrations.md).

## MCP

- Transport: stdio child `ibis -mode stdio -runtime-mode plugin`, or Streamable HTTP attach to a daemon
- Namespace: `ibis` (ready when the Rust binary `ibis` is on `PATH`)
- Empty window (no folder): the handshake still succeeds by design; SurrealDB/ingest stay off until a workspace is bound

## Data

- Default plugin knowledge dir: `%LOCALAPPDATA%\ibis\plugin` (override with `IBIS_DATA_DIR`)
- Separate from a personal HTTP daemon (`ibis run` on `:3030`)
- Prefer one personal daemon and `IBIS_MCP_URL=http://127.0.0.1:3030/mcp` for a shared runtime
- Memory context: call `load_session_context` at most once for current team truth
- Capture: the harness hook calls `ibis hook <harness>`; no capture logic lives in JS

## Commands

- **Ibis: Status** — readiness summary (STATUS, AI, ticketing, workspace)
- **Ibis: Open Settings** → MCP `settings_open_ui`
- **Ibis: Remember** → MCP `memory_add` with kind `decision` / `fix` / `rule`
- **Ibis: Set working state** → MCP `set_working_state` for the current task/branch
