# IDE and client integrations

**Date:** 2026-11-07
**Status:** F3 positioning docs — verified against the repo surfaces listed below

Every surface talks to the same Ibis MCP server: the full tool registry (64
tools) over Streamable HTTP at `/mcp`, or the same registry through a stdio
child (`ibis -mode stdio -runtime-mode plugin`). What differs is how a surface
connects, what extra UI it gets, and how it attributes shared memory rows.

## Integration matrix

| Surface | Connection mode | What it gets | Team server attach | Actor identity | Doc |
|---|---|---|---|---|---|
| **VS Code extension** (`vscode-extension/`) | `ibis.runtime.mode`: `auto` (default — always-on personal daemon at `http://127.0.0.1:3030/mcp`, Start/Stop Daemon UX) · `attach` (custom `ibis.runtime.mcpUrl`) · `spawn` (isolated stdio child, back-compat) | Full 64-tool MCP registry; **memory tree + Workstreams tree views** with inline curation (Share / Archive / Supersede / Update, owner-guarded), pending-review badge and Accept/Archive actions; **Health status bar item** (worst severity + advice count) and **Ibis Assistant: Health Report**; session-contract chat instructions; Settings UI | Yes: `attach` + `ibis.runtime.mcpUrl: http://<server>:3030/mcp` | Setting `ibis.identity.actor` → `X-Ibis-Actor` header on every attach request; on a LAN server the header is ignored (loopback-only trust), so agent flows also pass the tools' `actor` argument | [vscode-extension/README.md](../vscode-extension/README.md) · [team_server.md §5](team_server.md) |
| **Cursor plugin** (`cursor-plugin/`) | stdio spawn `ibis -mode stdio -runtime-mode plugin` from `mcp.json` (default); attach via `IBIS_MCP_URL` (shared personal runtime) or the mcp.json http variant | Full MCP registry through the spawned/attached runtime; 4 commands (Open Settings, Status, Remember, Set working state); readiness rule + skill; session hooks (`sessionStart` command → bounded team recall, prompt fallback, `stop` command → `ibis hook cursor`) | Yes: switch `mcp.json` to the http variant `{ "url": "http://<server>:3030/mcp" }` (also printed by the discovery document on `GET /`) | No client header — the agent passes the tools' `actor` argument (the header is honored from loopback peers only) | [cursor-plugin/README.md](../cursor-plugin/README.md) · [team_server.md §5](team_server.md) |
| **Copilot CLI / chat plugin** (`plugin/`, Agent Plugins 1.0) | `plugin/mcp.json`: stdio spawn (default, daemon-less) or http variant | Skills (`/ibis usage`, readiness, status, remember, set-working-state, plus experimental `ibis-sync-copilot-memory`); `sessionStart` contract + bounded team recall (`session-start.mjs`), `agentStop` one-line capture (`ibis hook copilot`); `ibis-forensics` / `ibis-curator` agents; `nightly-ingest` / `weekly-consolidate` automations | Yes: `plugin/mcp.json` → the http variant above | Tool `actor` argument from the agent harness; no client header | [plugin/README.md](../plugin/README.md) · [team_server.md §5](team_server.md) |
| **MCP App — "Ibis Assistant Memory Curator"** | Same Streamable HTTP `/mcp`; served by the runtime as the SEP-1865 app resource `ui://ibis/memory-curator` | Interactive view over typed memory rendered inline by MCP Apps-capable clients (experimental in VS Code chat, `chat.mcp.apps.enabled`); the text tool result is always present (guaranteed fallback) | Inherits the attach mode of the client that renders it | Inherited from that client | Served by `crates/ibis-httpserver/src/curator.rs` (no operator doc yet) |
| **Claude Desktop** | stdio via the bundled `mcp-bridge` binary, forwarding to Streamable HTTP | Full MCP registry (the bridge is transport-only) | Yes: `mcp-bridge -url http://<server>:3030/mcp` | Tool `actor` argument | [CLAUDE_INTEGRATION.md](CLAUDE_INTEGRATION.md) |
| **Plain CLI** (`ibis memory …`, `ibis ask …`) | Resolves `127.0.0.1:<port>` from the local `config.json` | Memory and graph commands without an IDE | Server host itself only — pointing the CLI at a remote team server is a documented gap, not a supported path | `IBIS_ACTOR` env / `actor` argument | [team_server.md §5](team_server.md) |

Notes on what is verified where:

- The **Copilot CLI** harness is not separately documented in-repo: the
  `plugin/` package is Agent Plugins 1.0 and its install/verification steps
  target VS Code chat plugins; the hooks were checked against the GitHub
  Copilot hooks reference ([plugin/README.md](../plugin/README.md)). Treat the
  CLI wiring as expected-to-work, not documented here.
- The **actor header** is trusted only from loopback peers (`X-Forwarded-For`
  is ignored, so proxies cannot mint an actor); remote/LAN clients attribute
  through the tools' `actor` argument, and requests without one land as
  `unknown`. Personal-memory authorization stays team-only for remote peers.
- **VS Code has no stop hook.** The extension surfaces typed memory, the review
  badge/actions and explicit **Ibis: Remember** capture. WQ-12 F8 adds
  **Ibis Assistant: Capture Session**: it snapshots the workspace git state
  (status, diff stat, recent commits) plus an optional summary through MCP
  `capture_session_delta` (`harness=synthetic`, bounded/redacted by the runtime).
  The session-contract instruction also tells agents to call
  `capture_session_delta` once at the end of a durable turn when a transcript
  path exists, or `capture_observation` when it does not. Automatic hook
  capture remains Cursor/Copilot/Claude Code/OpenCode only; no transcript API
  is required for the VS Code path.
- Client surfaces (stdio children, `spawn` mode) never start the continuous
  consolidation loop; the daemon owns it (`--consolidate` or
  `ai.consolidation.enabled`). A plugin child has a bounded one-shot fallback:
  after a successful capture, when no daemon answers on the loopback port, it
  runs one background pass (`max_items 5`, 180 s budget, the WQ-10
  `consolidation` duty lease, fail-open). A reachable daemon keeps sole
  ownership.

## Live Activity in VS Code (WQ-15)

The Ibis container has two views: **Activity** (webview, first) and **Memory**
(tree). The runtime publishes a content-free activity ring at
`GET /api/v1/activity` and pushes it over SSE
`GET /api/v1/activity/stream` (snapshot + activity + resync, 15 s heartbeat);
the MCP resource `ibis://activity` exposes the same snapshot to agents. The
extension consumes SSE, falls back to polling when the stream is unavailable,
and in `spawn` mode (no HTTP listener) summarizes `system_status` + recent
memories. Settings: `ibis.activity.enabled` (default true),
`ibis.activity.pollIntervalSecs` (default 2), `ibis.activity.showFinished`
(default true) and `ibis.activity.notify` (`off`/`failures`/`all`).

The Activity view shows in-flight tool calls and E16 tasks with progress, new
memories, log analysis, log sources and the review queue. **Cancel** calls
`POST /api/v1/activity/{id}/cancel` (durable tasks only; tool calls finish on
their own), **Open / Edit / Archive** use the memory tools, **Accept / Reject**
uses `memory_review`, and **Confirm / Mute / Re-infer** use the existing
`/api/v1/logs/sources/*` routes. Events carry ids, tool names, project keys,
statuses, counters and percentages — never memory content, log lines or
absolute paths (memory titles are bounded labels and tool errors/progress pass
through a path redactor).

## Health in VS Code (WQ-14 T2.2, merged in WQ-15)

The extension has **one** status bar item. It combines the backend mode, the
live activity summary and the worst product-health severity
(`ok`/`degraded`/`error`/`disabled`): `$(sync~spin) Ibis · N` while actions
run, `$(warning)` on failures, `$(error) Ibis offline` when the daemon is
unreachable. Clicking opens the Activity view. The health half polls the
authenticated `GET /api/v1/health/report` derived from the existing
`ibis.runtime.mcpUrl` / `IBIS_MCP_URL` (no hard-coded localhost) and is
fail-open: an unreachable or untrusted report leaves the item on the
backend/activity signal, never a toast. Settings: `ibis.health.enabled`
(default true) and `ibis.health.pollIntervalSecs` (default 60; effective
minimum 15 s; `0` disables polling). The poll is skipped while the daemon is
offline.

**Ibis Assistant: Health Report** opens a quick pick with the status, summary
and advice; the full text also lands in the Ibis Assistant output channel. In
`spawn` mode there is no HTTP listener, so the command falls back to the
`system_status` MCP tool. Settings Health tab details and the `ibis health
advice` CLI are in
[ai_and_settings.md § Settings Health tab](ai_and_settings.md#settings-health-tab-and-advice-cli-t22).

## VS Code 1.146/1.147 — stato (24/11/2026)

- **MCP provider**: invariato; le definizioni dell'estensione sono forwardabili al
  Copilot runtime ma non seguono il ciclo di vita dell'estensione (LM bridge escluso).
- **Agents window**: ibis non dichiara ancora `capabilities.agentsWindow.supported`;
  hardening e decisione in P0/P1 del
  [piano 1.146/1.147](planning/2026-11-24-vscode-1.146-1.147-plan.md).
- **MCP App**: VS Code 1.146/1.147 include correzioni per il caricamento delle app
  nell'Agent Host; il Memory Curator va ri-testato (P0). Il fallback testuale resta il
  contratto.
- **Skills over MCP**: non ancora servite dal runtime; piano P2 con fonte unica in
  `crates/ibis-skills`.

## Harness profiles (G20)

The wiring matrix above is committed as
[harness/profiles.json](../harness/profiles.json) (version 1) and pinned by
`crates/ibis-server/tests/harness_matrix_test.rs`: changing `plugin/mcp.json`,
`cursor-plugin/mcp.json` or the VSIX defaults without updating the descriptor
fails CI.

Per-host runtime behavior lives in `config.harness` (server-side): `match` on
`clientInfo.name`, `sampling: auto|never`, `hidden_tool_groups`
(`ticketing`, `settings`, `optimize`). Default = no hidden groups, sampling
`auto`, 64 tools unchanged. Hiding `settings` also hides `settings_open_ui`,
which the VS Code **Ibis: Open Settings** command, the Cursor Status/Settings
commands and the Copilot status skill call - do not apply that profile to
those surfaces. See
[ai_and_settings.md](ai_and_settings.md#harness-profiles-g20).

## Session capture (WQ-12)

Every supported harness calls the same one-line hook: `ibis hook <harness>`.
The Rust reader normalizes the native transcript, redacts secrets, writes a
bounded digest through `capture_session_delta`, and the consolidation loop
extracts typed memories. No capture logic lives in the hook script.

Capture is on by default (`memory.capture.mode=hybrid`): the digest is written
at every stop, and signals only choose fast-path vs nightly queue. `full`
extracts on every digest, `signals` uses the signals as a gate (opt-in), and
`off` disables capture. Digests are redacted and bounded, never a transcript
archive, and undistilled digests expire after `retention_days` (default 14).
Rollback: `memory.capture.mode=off`.

| Harness | Hook | Native transcript |
|---|---|---|
| Cursor | `stop` command `ibis hook cursor` | JSONL `{"role","message":{"content":[…]}}` |
| Copilot CLI | `agentStop` command `ibis hook copilot` | JSONL `session.start`/`user.message`/`assistant.message`/`tool.execution_complete` |
| Claude Code | `Stop` command `ibis hook claude-code` (`claude-plugin/`) | JSONL `{"type","message","sessionId","isSidechain"}` |
| OpenCode | `session.idle` plugin (`opencode-plugin/`) → `ibis memory capture --harness opencode --transcript -` | `opencode export` `{info, messages:[{info, parts}]}` |

An unknown or malformed transcript falls back to a bounded raw tail
(`fallback=true`) instead of losing the capture. The hook prints `{}` and exits
0 on every failure, so a broken capture can never block the agent.

Memory topology (WQ-12 T0.4): the daemon is the primary owner of the
continuous consolidation loop. In a plugin-only topology (spawned stdio child,
no daemon answering on the discovered loopback endpoints — `IBIS_MCP_URL`,
`cfg.port` default 3030, then fallbacks 3030/3031) the child distills at
session end with one bounded background pass: `max_items 5`, 180 s budget, the
same WQ-10 `consolidation` duty lease and epoch fencing as the daemon. Two
children on one store never run two passes (a held lease is a no-op, an expired
lease is taken over with a new epoch); a reachable daemon makes the child do
nothing. Discovery is bounded (250 ms per dial, 500 ms total) and a foreign
listener only skips the child pass. The pass is fail-open: a failed, held or
lost lease never breaks capture or the plugin. Setup text: **for continuous
memory start the daemon; the plugin alone distills at session end**
(`plugin/STATUS.md`, `plugin/README.md`).

## Session-start recall (WQ-12 T1.4)

`sessionStart` injects a small, deterministic recall block in addition to the
session contract. The CLI owns selection/formatting; the hooks are thin
runners.

| Harness | Hook | Command |
|---|---|---|
| Cursor | `sessionStart` command | `ibis memory session --format cursor --hook-payload --limit 5 --max-chars 2400 --visibility team` |
| Cursor (fallback) | `sessionStart` prompt | contract only; fallback for Cursor versions that do not run the command hook |
| Copilot | `sessionStart` command | `session-start.mjs` runs `ibis memory session --format text --workspace <cwd> --limit 5 --max-chars 2400 --visibility team`, merges the contract and caps `additionalContext` at 6000 code points |

The CLI calls `load_session_context`, the T1.3 default read path: current rows
only, `details.review=pending` hidden, personal rows only for a trusted actor.
The renderer keeps `rule`, `constraint`, `decision`, `fix` and `gotcha` (in
that order), dedupes by id, caps each item at 480 chars and the block at 5
items / 2400 chars by default. `--visibility team` is the only safe setting for
a shared hook: personal memories are local-only and must never be injected into
a team/cloud context. `--visibility all` is for an interactive local operator
only.

Fail-open: a missing CLI, a daemon/DB/AI error, a timeout or a malformed
session payload yields the existing contract (Copilot) or an empty
`additional_context` (Cursor), never a broken session start. The CLI and the
capture path already redact secrets; recall does not bypass that.

Plugin-only transport (WQ-12 F2): the spawned stdio child also binds a
**loopback Streamable HTTP MCP bridge** (`127.0.0.1:0`) and publishes
`mcp-bridge-<pid>.json` in the plugin data directory
(`%LOCALAPPDATA%\ibis\plugin` by default, `IBIS_DATA_DIR` override). The record
carries the URL, a per-process bearer token, the pid, the workspace and the
start time. The CLI probes the daemon first, then the live bridge files
(workspace match first), and sends `Authorization: Bearer <token>`; a stale
file is skipped by the TCP probe, and a transport failure falls through to the
next target. `IBIS_MCP_URL`/`IBIS_MCP_TOKEN` still win when set. This is what
makes `ibis memory session` (recall) and `ibis hook <harness>` (capture) work
with no daemon. The discovery directory follows `IBIS_DATA_DIR`; if the plugin
child uses a custom data dir, export the same variable to the hook/CLI so it
can find the record. Opt out with `IBIS_PLUGIN_BRIDGE=0`; the stdio MCP surface
is unchanged either way. The bridge uses the same `AppState` and tool registry as
the daemon, never starts the consolidation loop, and is fail-open (a bridge
error never takes down the stdio server).

## Memory automations (WQ-12 T1.5)

The Copilot plugin ships two agent automations over the same MCP tools. They
capture and distill; they are not report-only jobs.

| Automation | Schedule | What it does |
|---|---|---|
| `nightly-ingest` | cron `0 3 * * *` | `ingest_code`, `analyze_logs`, `memory_consolidate`, then the review queue: `memory_promote` for evidence-backed pending rows, `memory_review(action=archive)` for clearly-noise pending rows. Report: new `decision`/`fix`/`rule`/`constraint`/`gotcha`, pending rows, merged duplicates, archived noise, ticketing health. |
| `weekly-consolidate` | cron `30 10 * * 5` | Search per kind, duplicate/near-duplicate table, `memory_consolidate`, safe same-kind merges at the effective `ai.consolidation.safe_merge_similarity` bar (default 0.90; the tool reports it; the daemon loop keeps `dup_similarity_min` 0.80) and noise archive. Report: kept/updated/deleted per kind plus the highest-impact missing memory. |

Safe auto-apply is limited to the same-kind merge performed by
`memory_consolidate`, `memory_promote` for rows that already pass the
evidence/confidence gate, and `memory_review(action=archive)` for clearly-noise
pending rows. Both automations present a table and wait for human confirmation
before superseding or deleting a team typed memory and before accepting a
pending row below the bar. Neither hard-deletes a team memory; archive is soft.
Personal memories stay local-only and never enter a team row or the report.
The daemon loop is continuous; the automations are the explicit curated trigger
and the nightly report. When a daemon already owns a consolidation pass, the
tool says so and the automation does not start a second one.

Scheduled execution is host-owned (Agent Plugins 1.0 automations): the repo
ships the cron declarations and the prompts. VS Code has no scheduler; run the
same prompts from an agent session or the Copilot plugin. Sources:
[../plugin/automations/nightly-ingest.automation.md](../plugin/automations/nightly-ingest.automation.md),
[../plugin/automations/weekly-consolidate.automation.md](../plugin/automations/weekly-consolidate.automation.md).

## Team server

One shared runtime per team store ([docs/team_server.md](team_server.md)):
`ibis serve --team --bind <addr> --data-dir <path> [--consolidate]`, or the
official compose image (`deploy/docker-compose.yml`). Onboarding per surface:

- **VS Code**: `ibis.runtime.mode: attach` +
  `ibis.runtime.mcpUrl: http://<server>:3030/mcp`; set `ibis.identity.actor`
  so the extension's own calls attribute on shared rows.
- **Cursor / Copilot plugin**: switch the respective `mcp.json` to the http
  variant (`{ "url": "http://<server>:3030/mcp" }`).
- **Claude Desktop**: `mcp-bridge -url http://<server>:3030/mcp`.
- **CLI**: works on the server host (loopback resolution from `config.json`).

Trust boundary: no authentication — anyone who can reach port 3030 can read
team memory and write with any actor. The `X-Ibis-Actor` header is honored
only from loopback peers; LAN clients send the tools' `actor` argument
instead. Publish the port on a trusted network only.

## Related

- [memory_layer.md](memory_layer.md) — typed memory, review/promotion, recall, automations
- [runtime_modes.md](runtime_modes.md) — personal / plugin / server processes
- [ide_host_and_lm_bridge.md](ide_host_and_lm_bridge.md) — ide-host spawn/attach internals
- [team_server.md](team_server.md) — team server runbook
