# Changelog

All notable changes to the **Ibis Assistant for VS Code** extension are documented here.
The runtime changelog lives in the [repository root](https://github.com/fatterdev/ibis-assistant/blob/main/CHANGELOG.md).

## [Unreleased]

## [1.1.0] - 2026-12-17

- **Activity IA: at-a-glance sidebar, Operations panel, Runtime view (1.1.0)** —
  the owner decisions of 16/12 are implemented. The sidebar keeps only
  **Needs attention** (recent failures + pending review + log sources in
  review), **In progress**, **New discoveries**, the compact **product status**
  strip and the **Workspace** onboarding section (shown while a repo is new or
  has no memory, then auto-hidden). Recent, search and the full table moved to a
  wide **Operations** panel (`ibis.operations`, bottom by default, editor tab
  via `ibis.operations.openInEditor` / `ibis.operations.location`) with filters
  for status/kind/actor/client/project, search, master-detail, local **Dismiss**
  (7 days), confirmed **Archive** and the existing curation actions. The
  **Runtime** view owns the topology detail; MCP clients group by actor →
  client → session with sessions/stale/errors counts and **Copy diagnostics**,
  **Filter operations**, **Hide stale**, **Forget stale** (stale only, new
  `POST /api/v1/topology/clients/{id}/forget`; connected sessions return 409).
  Activity events now carry `client_id`/`client_name` (plus `actor`/`client`
  query filters) so the Operations filter is exact. Readiness, Usage and Status
  render inline (no quick picks, no output-channel dumps); Sync Copilot keeps
  opening Copilot Chat with the copy-command fallback. The Memory tree no longer
  carries the Workspace root or the Functions group.

- **Workspace readiness instead of “Open settings” (1.0.23)** — the Memory view
  now starts with a **Workspace** root that detects the git roots of the open
  workspace folders and shows, per repo, whether Ibis knows it, its canonical
  repo label/aliases, current memory count and indexed file count. Inline
  actions: **Scan code** (`ingest_code`), **Import memories** (`memory_import`
  from a JSON file) and **Open repo folder**. A **Functions** group exposes the
  `/ibis` commands as tree actions: Readiness, Remember, Set working state,
  Status, Usage and Sync Copilot memory (opens the Copilot Chat prompt). The
  empty Memory welcome no longer points at Settings; it points at the
  Workspace report. Runtime surface:
  `GET /api/v1/workspace/repos?projects=…` (trusted, read-only, content-free).
  Works with an older runtime through a `memory_list` fallback.

- **Search like a file search, usable corrections, inline details (1.0.22)** —
  the Activity **Find memory** box now behaves like the editor search: one
  compact input with a clear button, 300 ms debounced search, clickable result
  rows, highlighted matches, human labels instead of raw `mem_…` ids and a
  dense list instead of cards. Read-only memories (team rows owned by another
  actor, or derived observations) no longer offer an Edit that the backend
  rejects: the row explains why and offers **Supersede**, which prefills Quick
  capture and calls `memory_add` with `supersedes` (the original is kept). The
  correction form has a visible **Why this correction?** label and hint.
  **Details** now expands inline (status/project/actor/timestamps/message/ids)
  instead of dumping raw JSON into the Output channel; `ide-host` surfaces MCP
  `isError` results as exceptions so failed actions no longer report success.

- **Runtime topology, inline editing and search (WQ-15, 1.0.21)** — the
  Activity view gains a live **Runtime topology** section (Server, MCP clients,
  Database, AI providers, Health) fed by `GET /api/v1/topology` and refreshed
  every 10 s while visible: role/version/uptime/duties, connected MCP sessions
  with client name/version/protocol/actor/call counters, DB mode/latency/size/
  tables, per-`provider/model` AI calls/errors/tokens/latency and the configured
  endpoints (hosts only, no secrets). New memories and search results now have
  an **inline edit form** (title/content/correction note → `memory_update`) and
  the view has an internal **Find memory** box (`memory_search`); both keep
  focus and drafts while live events arrive. Runtime requirement: an `ibis`
  build with `/api/v1/topology` and the WQ-15 activity surface.

- **Live Activity UI (WQ-15, 1.0.20)** — the Ibis container is now one
  **Activity** webview plus the **Memory** tree. The runtime publishes a
  content-free activity bus over `GET /api/v1/activity` and SSE
  `/api/v1/activity/stream` (resource `ibis://activity`); the extension shows
  in-flight tool calls and E16 tasks with progress, new memories, log analysis
  and the review queue, and can **Cancel** durable tasks, **Open / Edit /
  Archive** new memories, **Accept / Reject** pending rows and **Confirm /
  Mute / Re-infer** log sources. One status bar item combines backend, live
  activity and health (`$(sync~spin) Ibis · N`, warning on failures, offline
  state); the second health item is gone. The Memory tree gains a **recent**
  root, hides empty kind roots, folds workstreams into the same view and shows
  a welcome state on an empty store. **Correct Memory** records
  `details.correction` for the consolidation loop. Quick Actions as a separate
  panel is removed (actions live in the view title and welcome).
  **Activity refinement**: human labels/statuses/workspace names instead of
  tool names and repo ids; **Needs attention** failures with fix actions
  (`Set actor identity`, `Open status`, `Check settings`); an inline **Quick
  capture** form (kind/title/content → `memory_add`) that keeps its draft and
  clears on success; **Recent** cards expose `Open working state`,
  `View memories`, `Open logs`, and memory curation actions; the empty state
  focuses the inline form. Runtime requirement: an `ibis` build with the WQ-15
  activity surface (including `attach_memory` for tool results carrying an id).

- **Actor attribution on team servers (1.0.19)** — on a non-loopback team
  server the runtime ignores the `X-Ibis-Actor` header (trusted from
  loopback peers only), so the VSIX's own writes landed as owner `unknown`.
  Remember (command/selection/file) and Set working state now also pass the
  tool `actor` argument from `ibis.identity.actor` / `IBIS_ACTOR`, matching
  the agent-mode flows on LAN servers (team_server §4).

- **Remember sends project_name (1.0.18)** — the runtime requires
  `project_name` on `memory_add` (add.rs), so every Remember flow (command,
  selection, file) silently failed against the team server with
  "project_name is required". All three now scope the row to the first
  workspace folder name, the same convention as `set_working_state`.

- **Memory detail opens on portable VS Code builds (1.0.17)** — the refresh-on-focus
  hook called `window.onDidChangeTreeViewVisibility` unconditionally; builds
  without that API (e.g. portable `a717861c07`) aborted activation mid-`registerMemoryTree`,
  leaving the `ibis-memory` detail provider unregistered and every row click
  failing with "Unable to resolve resource" (the tree itself kept working).
  The hook is now optional-guarded and the provider registers before any
  optional call in the activation path.

- **Runtime sync (1.0.16)** — packaging bump riding the WQ-7 SurrealDB 4
  runtime: project-scoped `memory_search` no longer mixes the graph scope
  predicate into the DiskANN statement (R7 gate `IR verification failed`
  fix) — the KNN window runs graph-free, widens once, and the scope filters
  the window in Rust. No extension surface changes; the spawned/attached
  runtime must be a 05/11 (or newer) `ibis` binary.

- **Actor identity + personal-claims knob (F4-A5, 1.0.15)** — new setting
  `ibis.identity.actor` (or the `IBIS_ACTOR` environment variable): in
  attach/daemon mode every MCP request the extension issues — initialize
  included — carries the `X-Ibis-Actor` header, so curation writes attribute
  correctly on shared servers and the **Update Content** guard (F4-A4) now
  matches the very identity the runtime sees. The ide-host attach path and
  its http stdio bridge forward the header; a LAN team server still
  attributes remote clients via the tools' `actor` argument (the header is
  trusted from loopback peers only). New setting `ibis.claims.personalMode`
  (`stub`, the default, | `db_only`) is forwarded to the runtime as
  `IBIS_CLAIMS_PERSONAL_MODE` for spawned children and daemons started with
  **Ibis Assistant: Start Daemon** (only when explicitly configured, so a
  runtime `config.json` choice survives; a daemon started elsewhere keeps
  its boot-time policy). **Status** reports the effective actor and claims
  mode. Requires the F4-A5 runtime (the `IBIS_CLAIMS_PERSONAL_MODE`
  override).
- **Workstreams view + inline curation menu (F4-A4, 1.0.14)** — the
  activity-bar container grows a second tree, **Workstreams**: roots come
  from MCP `memory_workstreams` (name + current-member count, ordered by
  most recently touched), children from `memory_list(workstream=…)` under
  the shared `ibis.memory.statusFilter` (both view titles show `all` while
  the unfiltered browse is active). Entry rows of both views carry an inline
  curation menu: **Share** to team (`memory_share`), **Archive**
  (`memory_update status=archived`, confirmed), **Supersede…**
  (`memory_add supersedes=…`, kind/visibility prefilled — the governance
  route for rows you cannot write), and **Update Content…**
  (`memory_update content`, re-embeds; offered on owner-matching rows, with
  a "create a superseding memory instead" fallback on governance errors).
  Every action toasts the compact result and logs the full tool output; the
  runtime's rejections (personal-row ownership) surface verbatim. Git-owned
  claims (the `store` marker projected by `memory_list`) are excluded from
  the menu entirely with the badge `git` and the tooltip "repo is source of
  truth — supersede via `.ibis/claims/` commit". Both trees **refresh on
  focus** — kind badges and expanded
  parents re-derive from embedding-free `memory_list` calls; search results
  are never auto-refreshed (rerun the search instead). Requires the F4-A3
  runtime plus the `store` marker in the `memory_list` projection.
- **Memory status filter (F4-A2, 1.0.13)** — the Memory tree browses only
  still-valid memories by default: new setting `ibis.memory.statusFilter`
  (`current`, the default, or `all`) is passed as `status` to MCP
  `memory_list` (kind browse) and `memory_search`. **Ibis Assistant: Toggle
  Memory Status Filter** (view-title filter button) flips the setting; while
  the unfiltered browse is active the view title shows `all`. Entry rows
  keep the status badge (`superseded` / `archived` / `stale`) in `all`
  mode. Requires the F4-A2 runtime (the `all` status marker on
  `memory_list`/`memory_search`).
- **Daemon attach by default (F4-A1)** — `ibis.runtime.mode` gains `auto`
  (new default): the extension attaches to the always-on personal daemon
  (`http://127.0.0.1:3030/mcp`, overridable via `#ibis.runtime.mcpUrl#` /
  `IBIS_MCP_URL`) instead of spawning a plugin child per window. The status
  bar shows **Ibis attach** when the daemon is reachable and
  **Ibis daemon offline** when it is not; the new command
  **Ibis Assistant: Start Daemon** launches `ibis start` detached and
  re-probes the endpoint (falling back to a manual-start hint). Explicit
  `spawn` keeps the per-window isolated child bit-for-bit; the MCP
  server-definition provider now advertises the HTTP definition of the
  daemon. `warnDualPluginChildren` targets the plugin-spawn + daemon
  combination with the documented team fix (plugin `mcp.json` http variant).
- **Revert product naming to Ibis Assistant** — VSIX id `fatterdev.ibis-assistant`,
  settings prefix `ibis.*`, commands "Ibis Assistant: *", MCP server label
  `Ibis`, vendored `@ibis/ide-host`, fixed `@ext:fatterdev.ibis-assistant`
  settings filter.
- **Engine bump** — `engines.vscode` and `@types/vscode` raised to `^1.144.0`
  (VS Code 1.144, Oct 2026); packaging toolchain updated to `@vscode/vsce` 4.x
  (required for OIDC trusted publishing).
- **Status bar item** — right-aligned item showing the effective backend mode
  (spawn/attach) with LM-bridge and MCP-provider indicators; tooltip carries the
  full status, clicking runs **Ibis Assistant: Status**, and any `ibis.*`
  settings change refreshes it.
- **Memory tree view** — activity-bar "Ibis Assistant" view listing memory
  kinds (decision, fix, rule, constraint, gotcha, design, fact, ask) with
  entries via MCP `memory_search`, free-text semantic search, refresh, and a
  read-only detail editor filled from MCP `memory_expand`.
- **Remember Selection / Remember File** — editor and Explorer context-menu
  capture via MCP `memory_add` with git provenance (`source_path` +
  `sha256:<hex>` `source_hash`, same scheme as HEAD ingest) so memories go
  stale when the linked file changes; the selection variant records the
  `file:start-end` range in the content.
- **Session-contract chat instruction** — `ibis-session-contract`
  (`chatInstructions`) ships the session contract (load session context once,
  tool selection map, memory hygiene) so agent sessions follow it without
  duplicating the plugin's `usage` skill.
- **Onboarding walkthrough** — 4-step "Get Started with Ibis Assistant":
  install the binary, choose spawn/attach, browse memory, remember with
  provenance.
- **Publishing pipeline** — manual `publish-vscode.yml` GitHub Actions workflow:
  VS Marketplace via OIDC trusted publishing (`vsce publish --oidc`), Open VSX
  via `ovsx` (`OPEN_VSX_TOKEN` secret), and the MCP registry listing from root
  `server.json`; `vscode:mcp/install` badge in this README registers the Ibis
  MCP server in one click.

## [0.2.0] — 2026-10-29

- **Rebrand to Threski Studio** — VSIX id `fatterdev.threski-studio`, settings
  prefix `threskiStudio.*`, commands "Threski Studio: *", MCP server label
  `threski`, vendored `@threski/ide-host`. The extension version stays 1.0.0
  until first publish; no functional changes beyond naming.

## [1.0.0] — Initial release

VS Code packaging for the Threski Studio runtime.

- **MCP server provider** — registers `threski` for VS Code agent mode (VS Code 1.101+), spawning an isolated `threski -mode stdio -runtime-mode plugin` child or attaching to a shared personal runtime over Streamable HTTP.
- **IDE LM bridge** — wires `vscode.lm` into the runtime's loopback bridge (`THRESKI_LM_BRIDGE_URL`, default port 39201) with optional model-family filter; embeddings stay on Ollama.
- **Commands** — **Threski Studio: Open Settings**, **Threski Studio: Open Extension Settings (VS Code)**, **Threski Studio: Show Output**, **Threski Studio: Status**, **Threski Studio: Remember**, **Threski Studio: Set working state**.
- **Extensive settings** — 22 `threskiStudio.*` settings covering runtime (spawn/attach, binary, data dir, extra args, auto-attach probes), MCP provider, LM bridge, Settings UI probing, memory defaults, status output, and verbose logging, with environment-variable fallbacks (`THRESKI_MCP_URL`, `THRESKI_BIN`, `THRESKI_DATA_DIR`, `THRESKI_WORKSPACE`, `THRESKI_LM_BRIDGE_PORT`, `THRESKI_LM_BRIDGE_URL`, `THRESKI_SETTINGS_URL`).
- **Diagnostics** — dedicated "Threski Studio" output channel logging activation, backend resolution, and status.
- **Official icon** — the Threski logo (128×128) and gallery banner matching the Cursor plugin.
- **Packaging** — vendored `ide-host` (generated at package time via `vscode:prepublish`), correct `.vscodeignore`, and `vsce package --no-dependencies` so the VSIX is self-contained and installable.
