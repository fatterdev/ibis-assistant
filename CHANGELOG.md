# Changelog

All notable changes to Ibis Assistant are documented here.

## [Unreleased]

## [0.3.0] - 2026-12-17

- **fix(memory): harness capture resolves the project from the repo root** -
  `capture_session_delta` now reads the CLI-injected `ibis_repo_state` root
  when `project_name` is absent and matches it against
  `projects[].working_repo_path`. Multi-project configs no longer fail every
  `sessionStart`/`agentStop` hook with `project_name is required`; the single-
  candidate fallback stays. The personal daemon now publishes
  `%LOCALAPPDATA%\ibis\personal\daemon.json` (loopback MCP URL + pid) and the
  CLI probes it before falling back to 3030, so hooks no longer depend on
  `IBIS_MCP_URL` or a `config.json` in the process CWD; hook transcripts larger
  than 2 MiB keep their recent tail instead of losing the capture. The Settings
  **Projects** tab edits the whole list (name, identity key, working repo path,
  branch) through the validated patch engine instead of requiring `config.json`
  edits, and the onboarding working folder now upserts its project instead of
  replacing the other repos.
- **fix(consolidation): skip memory rows without an embedding** - the duplicate
  candidate query filtered by kind/status/visibility but not
  `embedding != NONE`, so one un-embedded row failed the whole cosine query on
  every consolidation pass.
- **feat(activity): WQ-15 IA split - sidebar, Operations panel, Runtime view
  (extension 1.1.0)** - the sidebar is now the at-a-glance surface (Needs
  attention, In progress, New discoveries, product status, Workspace
  onboarding); Recent, search and the full table moved to a wide Operations
  panel (bottom by default, editor tab optional) with status/kind/actor/
  client/project filters, master-detail, local Dismiss (7 days) and confirmed
  Archive; the topology detail moved to a dedicated Runtime view with MCP
  clients grouped by actor → client → session and Copy diagnostics / Filter
  operations / Hide stale / Forget stale. Activity events carry
  `client_id`/`client_name` plus `actor`/`client` query filters, and
  `POST /api/v1/topology/clients/{id}/forget` drops stale sessions only (409
  when connected). Readiness/Usage/Status render inline; the Memory tree no
  longer carries the Workspace root or the Functions group.
- **feat(activity): WQ-15 live activity bus + UI surfaces** - process-local
  content-free ring (`crates/ibis-server/src/activity.rs`) fed by
  `tools::dispatch`, `ProgressReporter`, E16 `ResourceTaskEvents` and
  `memory_add`; `GET /api/v1/activity` snapshot, SSE
  `/api/v1/activity/stream` (snapshot + activity + resync, 15 s heartbeat),
  `POST /api/v1/activity/{id}/cancel` (durable tasks), MCP resource
  `ibis://activity`. The VS Code extension consumes it over SSE (polling
  fallback, `spawn` summary fallback) and renders an Activity webview with
  progress, new memories, log analysis, review queue and interventions
  (cancel/review/correct/log source actions). One status bar item replaces the
  backend + health pair; the Memory tree gains a recent root, hides empty
  kinds, folds workstreams and shows a welcome state. Quick Actions as a view
  is removed. No memory content, log lines or absolute paths enter the bus:
  memory titles are bounded labels and tool errors/progress pass through a
  path redactor. The Activity view uses human labels/statuses/workspace names
  and the IA layout above; successful tool results carrying `{id}` attach the
  memory id to the event (`attach_memory`).
- **feat(health): WQ-14 product telemetry & adaptive health** - content-free
  `health_snapshot`/`metric_sample`/`health_advice` (learning, usage,
  efficacy, storage, git, AI, runtime), `health` duty with the WQ-10 lease,
  deterministic advice engine (11 rules, hysteresis/cooldown/dedupe/outcome),
  `auto_safe` executor (whitelist, before/after audit, kill switch, no
  content/state mutation), 64th tool `system_status` + `ibis://health`
  resource with subscribe, session-start/footer, `GET /api/v1/health`,
  `/report`, `/advice`, `/trend`, `/metrics` (JSON + Prometheus), daily
  rollup/retention, Settings **Health** tab, VS Code badge/report and
  `ibis health advice`/`ibis doctor`/`ibis dynamics report`.
- **test(health): WQ-14 T3.1 24 h soak** - `scripts/wq14-t31-soak.ps1`
  completed 86,416 s on `4305c70`: 1,440 snapshots, 20,159 samples, 2 advice,
  light p95 1.56 ms, full p95 16.98 ms, absolute growth 48.58 MiB (journal
  27.20 MiB), DB-down recovery 1,443 -> 1,443 -> 1,447. The growth gate is
  journal-aware (relative < 100% OR absolute < 100 MiB, journal < 512 MiB):
  the first attempt was aborted at 1 h 15 m because the original gate
  measured the SurrealKV WAL, not durable data. Content-free audit, failover
  and rollback drill green.
- **docs(wq11): T2.5 AI assist dropped** - H4 is not executable (no 20 real
  headers with ground truth); the deterministic acquisition already confirms
  4/5 = 80% on the T0.1 families. The `ai_proposal`/`ai_assist` seam stays
  code-only and inert; AI remains out of v1.
- **feat(logs): WQ-11 T3.1 sink** - `crates/ibis-log-sink` (tracing Layer,
  `log` adapter, bounded drop-oldest queue, batching, gzip, `Idempotency-Key`,
  retry/backoff, automatic version header), CLI `ibis logs ship` (stdin ->
  NDJSON), Python/Node/Java/.NET/Go wire examples, and server-side gzip on
  `POST /api/v1/logs/ingest`. The producer is non-blocking; the file/spool is
  the durable channel. H5 is `partial` (no real third-party project yet).
- **test(logs): WQ-11 T3.2** - unit + HTTP contract + real-router integration +
  live sink→spool→watcher drill + crash/replay + H6. A 500-line batch killed
  before the spool drain replayed the whole file after restart (one
  `log_file` row, no duplicates); the raw lines stay in the file, the graph
  keeps metadata only. 30-minute load: 36,000 lines / 371 batches / 0 dropped
  / 0 errors, file 36,371 lines (371 provenance headers), offset=bytes=766,408,
  spool `.ready=0`, daemon working set ~39.9 MB.
- **docs(logs): WQ-11 T3.3** - new `docs/log_ingestion.md`, async/sink section
  in `docs/log_analysis_pipeline.md`, team-server cross-link; discovery
  already gates the async endpoints on `http.mode=async`; no new MCP tool.
- **docs(wq11): T4.1/T4.2 deferred** - no experiment/requirement for
  OTLP/WebSocket/dedicated log DB (H6 is covered by file/spool; a raw-log DB
  violates "analyze, not collect") and no measured demand for a per-source
  data heuristic.
- **ops(wq10): T3.2 security/ops drill** - TLS on Docker 29.9.2/WSL:
  `surrealdb/surrealdb:v4.0.0` + `caddy:2` reached healthy, `curl` returned 200
  with the local CA and `wss://localhost:8443/rpc` opened. Two compose fixes:
  the distroless 4.0 image needs the exec-form healthcheck
  (`/surreal is-ready --endpoint http://127.0.0.1:8000`), and Caddy needs
  `auto_https disable_redirects` (not `off`) to issue the local-CA leaf. The
  runbook now carries the trust boundary, TLS, backup and version-skew
  contract.
- **ops(wq10): T3.3 rollout verified** - `db.mode=embedded`,
  `runtime.leases.enabled=false`, role `all` + five duties are the stock
  defaults; remote is opt-in; embedded baseline 500 ops, p95 11.16 ms, 0
  errors/missing/duplicates.
- **ops(wq10): T4.1 log-ingest duty dropped** - WQ-11 v1 does not need a
  per-source lease: file-first ownership + the spool drainer are single-writer
  per `logs_root`; no measured shared-`logs_root` requirement; HA stays out of
  scope.
- **ops(wq10): T3.1 two-client/failover suite closed** - 30-minute soak with
  2 clients: 36,420 writes / 3,642 searches, 0 errors, 0 missing/duplicates;
  3-client 120 s: 5,070 writes, 0 errors; mid-pass kill: takeover 9,152 ms
  (10 s lease), excess 17 ms, stale writes 0; schema owner 7/7, runtime 4/4,
  topology gating 2/2, identity parity 21/21. Test-only owner overrides
  (`BootstrapOptions.owner`, `TopologyRuntime::start_with_owner`) keep the
  in-process two-client tests valid after T2.4 made the owner id one value per
  process; production still uses the process-wide id. 4-5 clients remain
  unmeasured (`partial` upper bound).
- **fix(logs): WQ-11 T2.4 closure** - the H2 owner kit
  (`scripts/wq11-h2-review-kit.ps1`, `docs/planning/2026-11-28-wq11-h2-owner-kit.md`)
  starts an isolated daemon on the three T0.1 fixture families and produced
  **4/5 auto = 80%** with the only review row confirmed in **12.97 s**
  (screenshot in `docs/planning/assets/`). The log-source detail path now
  accepts the canonical `⟨key⟩` id plus the ASCII `?key?` rendering, normalizes
  both, and rejects a non-`log_source` table before interpolation. The T2.4
  residual register is closed with terminal states (`deferred`/`accepted`);
  review stays default-off. No behavior change at default.

- **feat(topology): WQ-10 T2.4** — `GET /api/v1/runtime/status`,
  `ibis runtime status` and the read-only Settings **Runtime** tab share one
  payload (`self`, `role`, `leases`, `peers`, plus `held_by_self`/`is_self`
  and honest degraded warnings). `lease::list` backs the view; `owner_id` is
  one `OnceLock` value per process so the schema lease and the peer/duty
  leases carry the same owner. Verified with two clients on one store (2
  peers, A owns the five duties, B sees `held_by_self=false`).
- **feat(logs): WQ-11 T2.4** — "Log sources" review/monitor: one read model
  (`auto/review/manual/stale`, evidence, file/anomaly counts) over
  `GET/POST /api/v1/logs/sources[...]`, `ibis logs sources`, the Settings
  **Logs** tab and the read-only MCP `ibis://logs/sources[/{id}]`. Review
  actions (confirm, apply-pattern, mute/unmute, re-infer, bulk confirm) are
  gated by `log_ingestion.review.enabled`; the source identity is immutable
  and re-infer returns a proposal. Additive `log_source` review fields,
  `log_file.last_seen_at` and the `has_entry` anomaly edge. Verified on the
  committed H2 fixtures (4/5 auto = 80%, 1 review) and a live
  auto/review/stale probe; 7+8+3 new tests, clippy/fmt green.
- **refactor(wq13): remove the legacy identity bypasses (B6)** — wave B
  cleanup: `project_record_id` / `semantic_project_record_id` /
  `project_record_id_for` are deleted; `repo_record_id` is assigned-id-only
  (a display name is rejected and read paths select nothing, never an
  unfiltered read); the ingest git/code/logs lanes take the assigned
  `repo:<ulid>` plus a display label (the basename no longer becomes an id);
  `repo.name` loses every reader in favour of `repo.label` (the memory/ingest
  paths fill it only at creation, for the schema-required column); the
  dynamics cluster state carries the assigned
  repo id instead of re-deriving it from the cluster-key part; `memory_insights`
  joins the scope union; `details.scope` stays the C7 free-text filter. The
  stale WQ-9 "no session table" live assertion is replaced by the B2 session
  contract. No new MCP tool; contract + discovery fixture unchanged.
- **feat(wq9): memory dynamics - structural invalidation, payload caps, hot
  reload, shadow window and 100k soak** - completes the open WQ-9 work and
  opens the 2-week shadow window:
  - **T3.4 structural invalidation** (`7126707`): batched `derived_from` →
    `source_file` anchor/content comparison, `structural_state`
    `changed`/`deleted`/`valid`, a reflection task on signature/removal
    (idempotent `active_key`), path fallback for deleted sources, pinned/slow
    status safe; `memory_add` persists `memory.anchor_hash`; the pass runs
    before the legacy stale pass. 12 unit + 1 live test.
  - **T3.5 decay sweep** (`bc7c9cc`, `74d68f3`): daily E16 sweep, glial edge
    decay, stale floor, pinned/slow safe; batch tuned 500→1000, 10k quiet gate
    **1.957 s** (<2 s, test threshold unchanged), idempotent.
  - **T4.2 payload caps** (`1c95805`, `2cc8669`, `184773e`): additive session
    tiers/budget, `fixed_sections_max_tokens` (default 1500; rules > failures
    > working state) and a UTF-8-safe head/tail cap on the `memory_expand`
    main body (`main_truncated`/`main_original_tokens`); lineage keeps its own
    budget; old clients decode.
  - **T4.2-R3** (`a654edd`): optional `ask_project.session_id` feeds
    `memory_access`/`distinct_sessions`; the tool count stays 63 and the
    argument is optional (contract + discovery fixture updated).
  - **config hot reload** (`06172de`): `notify` v8 watcher on the loaded
    config, 500 ms debounce, atomic `SearchService::with_dynamics` swap with
    the process-local buffer shared, invalid JSON keeps the old settings, and
    the maintenance loop starts for daemon runtimes.
  - **T5.2 shadow** (`b0cc773`): isolated `ibis-shadow-wq9` store live on
    3031/18011, 12 seed memories, first reviews, plugin wrapper installed with
    backup; `dynamics_shadow` telemetry stays on the DEBUG target and the
    dedicated JSONL sink is designed but deferred.
  - **T5.3 100k soak** (`a9a3c5e`, `6cb7342`): 1k-file/10k-memory/100k-access
    harness with `-Reset` and no git claims; final 10k run: seed **0 errors at
    50 QPS** (p95 71.02 ms), search **0 errors**, p95 **599.80 ms** vs baseline
    617.84 ms (-18.04 ms), p99 673.44 ms, DB +541,648 B (5.4 B/access), no
    OOM/restart. **T5.3-R1 fixed:** the repo-side
    `has_memory`/`has_reasoning` materialization was the 54% seed-conflict
    hotspot; it is removed (edge tables + memory-side materialization intact).
  - **Gates:** `cargo fmt --check`, clippy `-D warnings`, full workspace tests
    (529 `ibis-search` lib tests), live SurrealDB suites (128 tests),
    `eval dynamics` 9/9 (amnesia 0, regret 0, savings 0.60, promotion 12/12),
    A1 21/21 (MRR 0.952 / r@5 0.976 / r@15 1.0) and smoke 75/30.
- **feat(wq9-t52): OpenCode V2 shadow plugin** (`5673196`) - the desktop app
  is OpenCode v2.4.1, so the V1 wrapper was replaced by a V2 plugin directory
  (`scripts/wq9-shadow/plugin-v2/`, `Plugin.define` + `setup(ctx)`). It keeps
  the same shadow pins and the five fail-open hooks: `session:context` recall,
  `tool:execute.after` content-free telemetry, `session:experimental.idle`
  capture (V2→V1 transcript adapter), `session:compaction` continuity and
  `permission:evaluate` opt-in read-only allow. 49/49 smoke; verified on the
  real 2.4.1 runtime with all five hooks registered; installed globally with
  backup and loaded via `opencode-cli reload`.

- **feat(wq12): Wave 2 - merge bar, plugin bridge, VS Code capture, nightly
  live eval** - four follow-ups close the WQ-12 residual limits:
  - **F6 merge-bar parity:** new `ai.consolidation.safe_merge_similarity`
    (default `0.90`) for the explicit `memory_consolidate` tool and the
    automations, with an optional per-pass `similarity_min` override; the
    daemon loop keeps `dup_similarity_min` (`0.80`). The floor is snapshotted
    in the durable task params, and the automation prompts read the effective
    bar from the tool result instead of hard-coding it.
  - **F2 plugin-only transport:** the spawned plugin child publishes a
    loopback Streamable HTTP MCP bridge (`mcp-bridge-<pid>.json` in the plugin
    data dir, per-process bearer token). `ibis memory session` and
    `ibis hook <harness>` probe the daemon, then the live bridge records, with
    transport-only fallback and fail-open. Plugin-only recall and stop capture
    now work with **no daemon**; opt out with `IBIS_PLUGIN_BRIDGE=0`. The
    bridge never starts the continuous consolidation loop.
  - **F8 VS Code capture:** new **Ibis Assistant: Capture Session** command
    (workspace git status/diff/commits + optional summary, bounded 6000-char
    digest through `capture_session_delta` with `harness=synthetic`) and an
    end-of-turn rule in the session contract (agent calls
    `capture_session_delta` when a transcript path exists, otherwise
    `capture_observation`). No transcript API dependency.
  - **F10 nightly live eval:** local Windows Task Scheduler runner
    (`scripts/nightly-live-eval.ps1` + hidden VBS + registration) for replay,
    Strix live `memory-capture` (`--repeat 3` median) and SurrealDB
    retrieval/observations, with per-run `summary.json`, logs, retention and
    optional `gh issue`. The repository CI stays replay-only.
  - **Gate fixes on the integrated branch:** the legacy plugin e2e test now
    expects the 48-tool core surface (WQ-12 review/promote/workstream tools);
    the live-logs test supplies the `review` field added by WQ-12 T1.3; and
    the WQ-9 T3.3 multi-slot write wraps the `IF … THEN` body in a block so
    SurrealDB 4.0 accepts more than one `UPSERT`. Full workspace tests pass
    with `IBIS_LIVE_REQUIRED=1` (123 suites), smoke-plugin 73/73, smoke-mcp
    23/23 against StrixEmbed, replay memory-capture green.
- **fix(wq12): close the Strix-dependent gaps and the known WQ-12 limits** -
  `smoke-mcp` now accepts an isolated `openai_embed` endpoint and passes 23/23
  against `StrixEmbed` (`nomic-embed-code`, 3584 dims); the live memory-capture
  gate is green on `StrixServer` (`qwen3.8-27b`). Consolidation now consumes
  `details.capture_priority` (`fast` rows first); `load_session_context` fails
  open when the embedding lane is down (rules/failures still load); the CLI
  gains `ibis memory review list|accept|archive` and `ibis memory promote`; the
  VS Code memory tree gains a first-class **pending review** root fed by
  `memory_review(action=list)`. Smoke-plugin 70/70.
- **feat(memory): WQ-12 T2.4 — memory-surface consolidation** - the memory
  surface is grouped and documented (canonical `MEMORY_TOOLS`), with a
  deprecation table and rename aliases: `memory_workstream_list` is the
  canonical workstream browse tool while `memory_workstreams` stays registered
  as a deprecated alias (same handler), and `provide_collaborative_memory` is
  deprecated in favor of `memory_add(kind=fact)`. Deprecated tools advertise a
  `DEPRECATED (use …)` description prefix; dispatch resolves aliases before the
  handler, so no client breaks. **62 -> 63 tools** (one alias), contract +
  discovery fixture lockstep, no tool removed or renamed in a breaking way.
- **feat(memory): WQ-12 T1.3 — review queue + evidence-gated promotion** -
  `details.review=pending` rows are no longer durable truth: the default read
  paths (`load_session_context`, `memory_search`, `memory_list`, `get_rules`,
  `recent_failures`, `ask_project`) hide them, and
  `memory_search`/`memory_list`/`recent_failures` accept
  `review=default|pending|accepted|all` (`pending` is the queue). New MCP tools
  `memory_review` (list/accept/archive: trusted-local governance, idempotent,
  soft archive, reviewer/note audit) and `memory_promote` (confidence ≥ 0.75
  plus evidence; `fix`/`gotcha` always need evidence, `decision`/`rule`/
  `constraint` may use an explicit reason) — **60 -> 62 tools**, contract +
  discovery fixture lockstep. The VS Code memory tree marks pending rows with
  a `pending` badge and offers Accept/Archive review actions. No auto-delete or
  auto-supersede of team memories.
- **feat(memory): WQ-12 T0.3/T1.2/T2.1 — native harness readers,
  multi-candidate extraction, eval gate + `hybrid` default** -
  Cursor/Copilot/Claude Code/OpenCode readers in Rust normalize native
  transcripts into the canonical event stream (fail-open raw tail), and the
  hook is one line (`ibis hook cursor|copilot|claude-code|opencode`, plus the
  Claude plugin and the OpenCode `session.idle` plugin). The consolidation loop
  now branches on `details.capture=session_delta` and runs
  `extract_session_delta` (multi-candidate `create|merge|noise|supersede`,
  per-kind rubric, evidence, no invented ids) instead of single-memory
  distillation. `ibis eval memory-capture` scores precision/recall per kind,
  noise, secret leakage and the token budget; the replay dataset is CI-safe
  and the live gate passed on the local `qwen3.8-27b` and on
  `deepseek-ai/DeepSeek-V4.1-Flash-1017`. The product default flips to
  `memory.capture.mode=hybrid`.
- **feat(memory): WQ-12 T0.1/T0.2 — automatic session capture** -
  `memory.capture.*` (modes `full|hybrid|signals|off`, bounded digest,
  retention, redaction, `capture_policy.v1`, canonical fast-path signals)
  and the resolved `CapturePolicy`. The deterministic capture surface ships:
  core `capture_session_delta` (transcript → bounded/redacted digest,
  `capture_hash` idempotency, `details.capture=session_delta`), CLI
  `ibis memory capture --transcript/--digest`, and the dedicated MCP tool
  `capture_session_delta` (**59 -> 60 tools**, contract+fixture lockstep).
  Operational defaults: `ai.consolidation.enabled=true`,
  `ai.observations.enabled=true`, `memory.dynamics.enabled=true` in
  `shadow` with every subsystem still off. The T0.1/T0.2 staging shipped
  `memory.capture.mode=off`; T2.1 flipped the default to `hybrid` after the
  eval gate. Rollback is the four flags. New redaction contract covers provider
  tokens, auth headers, key/value assignments, URL credentials and PEM keys.
- **feat(memory/logs/topology): WQ-9 T2.5/T3.3/T5.3, WQ-10 T2.3, WQ-11
  T2.3** - reflection tasks now execute (momentum priority, D13
  `SURPRISE:`/`INVARIANT:` prompt, cooldown idempotency, invariant verdict);
  fast-weight clusters move to `memory_cluster_slot` (one row per slot) with a
  process-local `AccessAndSynapseBuffer` (2 s / 256 entries), closing the
  T1.3 ~600 ms flat `K×dim` rewrite (live: per-slot p95 51 ms vs 599 ms,
  buffered event 9.1 µs, 14 B/event). `project_key` gains a semantic resolver
  (explicit → url → origin → folder), boot preflight and a shared record-id
  helper; log enrichment resolves the log's own commit/tag/branch/nearest
  ancestor and reads `file_at_commit`/`git show` instead of HEAD, without
  contaminating `project.baseline_*`.
- **feat(ai): WQ-8 endpoint registry, agent backends and settings UX
  (S1-S7)** - `ai.endpoints` is a named registry for HTTP chat/embedding
  dialects (`openai_chat`, `openai_embed`, `anthropic_messages`, `gemini`,
  `ollama`) and agent kinds (`claude_code`, `codex`, `opencode`, `muse`,
  `antigravity`, `pi`); `ai.agent_backends` configures the six vendor CLIs
  (detection/version drift, auth/login, permissions, limits, delegation,
  usage). Legacy `clouds.*` and `ai.embedding.provider|url|model` stay readable
  forever and migrate in memory with warnings. `ai.embedding.endpoint|model|
  dimensions` supports external embeddings with variable dimensions; the
  DiskANN DDL derives from the configured dimension, a mismatched store is an
  honest boot error, and the L2 cache stays dimension-keyed. `AppState.ai` is
  hot-swappable (`rebuild_ai`), so endpoint/agent/default/embedding changes
  apply without a restart; only structural changes report `restart_required`.
  The Settings SPA gains Providers, Agents, Embeddings, Defaults, Migration,
  Diagnostics and a guided first-run Onboarding screen (detection, presets,
  optional agent login with skip, embedding path, validated apply). The
  `config fast` wizard gets the same detection/presets/login/embedding steps,
  optional advanced endpoint/agent editors and a non-interactive
  `--preset "name;embedding=…"` form for CI. S6 adds delegated agent runs as
  E16 `agent_run` tasks (the **59th MCP tool**), the loopback Approvals queue
  and the Approvals screen; the tool-surface change is contract+fixture
  lockstep. 58 -> 59 tools.
- **feat(tasks): durable consolidation tasks (E16, ddofds)** - `task` table +
  `DbTaskStore`/`TaskRunner` with atomic claim, lease/heartbeat, `lease_epoch`
  fencing, per-item/per-scope checkpoints, bounded recovery, requeue on
  shutdown and boot prune. `memory_consolidate` returns the task id and never
  double-spawns; `ibis://tasks` / `ibis://tasks/{id}` expose the rows and
  `notifications/resources/updated` fires on state changes. New `tasks.*`
  config (lease/heartbeat/recoveries/retention, clamped by `TaskPolicy`).
  58 tools unchanged.
- **feat(telemetry): opt-in OpenTelemetry spans (F17, ddofds)** - `otel`
  Cargo feature (default off), `telemetry.otlp.*` config (endpoint,
  http/protobuf or gRPC, service name, parent-based ratio, static headers),
  `TelemetryGuard`/`shutdown_telemetry(5s)` and a `otel-build` CI job. Spans
  `mcp.tool`, `ai.generate`, `ai.embed`, `memory.consolidate` with a closed
  attribute whitelist (names/ids/counts only; no prompts, content, provider
  messages or absolute paths). Default build/config is inert and keeps the
  pre-F17 `fmt` output byte-identical.
- **feat(cli): one-way memory projection (G19, ddofds)** - `ibis memory
  project --target agents-md|claude-md [--project] [--path] [--branch]
  [--check] [--dry-run]` renders current team rules/constraints/gotchas into
  the owned `<!-- ibis:begin memory -->` … `<!-- ibis:end memory -->` region.
  Deterministic ordering/caps, marker-injection sanitization, atomic
  tmp+rename with EOL preservation, `--check` exit 0/1/2 and no read-back.
  No new MCP tool (`memory_export` reused).
- **feat(harness): per-host harness profiles (G20, ddofds)** -
  `harness/profiles.json` is the committed wiring descriptor (5 surfaces) and
  `harness_matrix_test` pins `plugin/mcp.json`, `cursor-plugin/mcp.json` and
  the VSIX defaults to it. New `harness.*` config resolves `clientInfo.name`
  to an ordered profile (`sampling: auto|never`, `hidden_tool_groups` for
  `ticketing`/`settings`/`optimize`), enforced by `list_tools`/`get_tool`/
  `call_tool`; `sampling=never` removes the MCP sampling leg. Default =
  current behavior, 58 tools unchanged.
- **feat(memory): observation synthesis, ingest hook and eval gate (C8 steps
  5-6, ddofds)** - the deterministic observation engine now has its opt-in LLM
  stage. `Optimizer::observations_pass` runs at the tail of
  `consolidate_loop`: `Full` reconcile per scope (team + personal owners,
  capped), then one bounded synthesis per derived backlog row (stale /
  `generated_by=fallback` / embedding-less) with the D13 byte-stable
  `OBSERVATION_INSTRUCTIONS`, `local:M` (`local_only:M` for personal), JSON
  name+summary with one retry on invalid/foreign ids, deterministic fallback
  when the provider is absent or fails, content embedding via the provider,
  bucket `system:memory_observations` and a `max_llm_summaries_per_pass` cap
  (default 10). The ingest hook (`refresh_stale_after_ingest`) reconciles
  `InvalidateOnly` after the staleness/anchors passes: zero LLM, zero
  embedding, zero creates. New `ai.observations` config (opt-in, family
  whitelist with warn-on-unknown, clamped limits, optional D11
  `observation_accept.v1` shadow). `ibis eval observations` +
  `evaluations/observations/dataset.yaml`: 8 golden cases pin exact
  memberships, scope isolation, hub defense, split/merge supersession and the
  `signature_hash` values (8/8 against the live 4.0.0 engine) plus a CI step
  in `retrieval-eval`. `DbCostStore` now UPSERTs so the new bucket materializes
  on the first pass; embedding writes rejected by the engine degrade to a
  write without the vector (summary never lost, vector retried next pass).
  Tests: ibis-optimization 63/63 unit + 1 live synthesis/idempotence,
  ibis-search 213/213 unit + 12 live observations, ibis-core config matrix,
  A1 retrieval baseline unchanged (21/21, MRR 0.952 / r@5 0.976 / r@15 1.0),
  clippy `-D warnings` green.

- **feat(ai): exact-match response cache with invalidation context (D12
  ddofds)** - new `ibis_ai::response_cache` seam: `ResponseCacheStore`
  (`get`/`put`/`prune`, best-effort like B6), a `CachedGenerate` provider
  decorator and the key `{call_site}:{model}:{sha256(context, full_prompt)}`
  (length-prefixed role/part fingerprint). v1 ships the exact-match tier only;
  the semantic tier stays out by design. Call sites opt in with
  `GenerationConfig::response_cache` (a `ResponseCacheSpec` that is
  `#[serde(skip)]`, so provider wire payloads are unchanged); every other call
  — `ask_project`/agentic, rerank, consolidation — stays a transparent
  pass-through. `AIProvider::cache_identity` supplies the model component and
  composite providers fingerprint their routing (tier models + cloud order for
  the hybrid router, ordered steps for the fallback chain and cloud pool), so a
  model switch cannot read a response cached under a different configuration.
  The three deterministic call sites opt in: semantic log analysis
  (`log_analyze`, context = resolved code-index HEAD), ingest rule synthesis
  (`rule_synth`) and ast-grep rule generation (`ast_rule_gen`) — the latter two
  with a SHA-256 fingerprint of the sorted `rules/*.yml` directory, so a cached
  proposal can never outlive the rule set it was produced against. Schema:
  `llm_response_cache` (`key` UNIQUE, `response`, `finish_reason`,
  `created_at`) + `ibis-server::assembly::DbResponseCacheStore` (record id =
  SHA-256 of the key, idempotent UPSERT, `RETURN BEFORE` prune) wired at
  assembly as the outermost reasoning decorator. Config `ai.response_cache`
  (`enabled` default **false**, `ttl_secs` default 7d, boot-time prune; no DB
  or disabled → transparent). A hit returns no usage metadata, so it bills zero
  tokens; provider errors and empty responses are never cached. Tests: ibis-ai
  172/172 (7 response-cache, router/cloud identity, local-only directive,
  config mirror), ibis-core
  56/56 (`ai.response_cache`), ibis-db 30/30 (table + UNIQUE), ibis-ingest-logs
  66/66 (end-to-end second analysis = 1 provider call), ibis-server live
  roundtrip/miss/empty/prune/UNIQUE green on the pinned 4.0.0 sidecar; workspace
  `cargo test` green, clippy `-D warnings` green.

- **feat(ai): bounded decisions with shadow-mode calibration (D11 ddofds)** -
  new `ibis_ai::decide` primitive: a single-turn typed question set
  (`DecideQuestion`: `Noul` | `Choice`) over a state returns
  `{"<id>": {"probs": {"<option>": p}}}`. The parser is strict - invalid
  JSON, unknown/missing options, probabilities outside [0, 1] or a sum
  other than 1 are an abstention, never a best-effort parse - and the
  confidence is the margin `max - second`. The abstention policy stays in
  the caller (`DEFAULT_AUTO_THRESHOLD` 0.75 / `DEFAULT_ESCALATE_THRESHOLD`
  0.40 are exported, not applied inside `decide`). The default route is
  `local:S`; `decide_with_hint` serves privacy-bound callers
  (`local_only:S`). The prompt follows D13 (byte-stable instructions →
  state → questions last) and uses 0.001 temperature because the provider
  layer treats 0.0 as the "unset" sentinel (0.0 would fall back to the
  model default, often 0.8). Shadow mode (`ai.decide.shadow`, default
  true) computes the `is_noise` decision next to the consolidation verdict
  and logs `decide_shadow` (`decision_llm`, `best`, `probs`, `confidence`,
  `agreement`, `rubric`) without changing behavior; the shadow measurement
  stays `local_only:S` for team and personal observations (it calibrates
  the tier-S model; a cloud fallback would measure the wrong model and
  spend cloud budget), the C9 deterministic pre-match stays zero-AI, and a
  failing decide disables the measurement for the pass with one warning.
  New labeled dataset `evaluations/decisions/cases.yaml` (40 cases, 20
  noise / 20 durable, rubric `is_noise.v1` pinned) plus
  `ibis eval decisions --provider ollama|openai_compat [--min-agreement X]
  [--auto-threshold X] [--escalate-threshold X] [--out report.json]`.
  Measured (08/11, local `qwen3.8-27b` via openai_compat; the tier-S
  `granite4.1:3b` is not installed on the host): 40/40 ok, agreement
  **0.975**, mean confidence 0.865, auto 35/40 at θ 0.75 with auto
  accuracy 1.000, 4 escalated, 1 default. The single miss
  (`d14_test_fixture_rows`) landed in the default bucket (confidence
  0.20), so the abstention policy would have escalated it; a prior run
  scored 1.000, so the residual is sampling variance at temp 0.001. Tests: ibis-ai 162/162
  (20 decide), ibis-core 55/55 (`ai.decide.shadow`), ibis-optimization
  41/41 (rubric/state/shadow invariants/log capture/dataset/report),
  ibis-server 63/63 (retrieval+decisions arg parsing); clippy
  `-D warnings` green.

- **feat(ai): per-task local model routing on S/M/L/XL tiers (D10 ddofds)** -
  the hybrid `ReasoningRouter` accepts `local:S`/`local:M`/`local:L`/`local:XL`
  hints (case-insensitive) plus `local_only:<tier>` for privacy-bound calls.
  Tier hints keep the existing contract: local tier first with cloud fallback
  (CPU-only + `use_cloud_when_no_gpu` still prefers cloud), while
  `local_only:<tier>` never leaves the machine. The per-tier providers are
  built at startup from `ai.reasoning.model_overrides` (a tier equal to the
  default local model is omitted; explicit `model` or
  `always_smallest_local=true` pins the local lane to one model) and Ollama
  pulls a tier model only when a call site first uses it. Call-site mapping:
  insight labels, log root-cause refinement and RAFT QA → `local:S`; team
  consolidation, analyzer/format discovery, ingest-rule synthesis and
  ast-grep rule generation → `local:M` (personal consolidation uses
  `local_only:M`, never cloud); the agentic ReAct ask → `local:L` (one
  provider pinned for the whole loop, no mid-task model switch). Routing is
  logged (`ibis_ai::router` `hint`/`tier`/`local_model`) and the assembled map
  is logged at startup.
  Tests: ibis-ai 141/141 (5 tier-routing cases), ibis-settings 23/23
  (`resolve_tier_models`), ibis-optimization 27/27, ibis-search 123/123,
  ibis-ingest-logs 65/65, ibis-ingest-code 45/45, ibis-server 61/61; clippy
  `-D warnings` green.

- **feat(memory): typed `details` per memory kind (C7 ddofds)** -
  `memory_add` and `memory_update` accept an optional JSON `details` object
  (stored as `DEFINE FIELD details TYPE option<object> FLEXIBLE`; nested
  keys flatten to bound dotted fields, arrays must hold scalars, keys are
  identifier-vetted). The per-kind rubric enforces one minimal key —
  decision → `scope`, fix → `root_cause`, constraint → `applies_to`,
  rule → `enforcement` (the rest — `alternatives[]`/`tradeoffs`,
  `symptom`/`remedy`, `until` — stays optional) — under
  `memory.schema_enforcement = "warn"` (default: accept with a warning) or
  `"strict"` (reject). Supersession now stays within one kind. The
  consolidation prompt asks for the rubric keys, persists grounded details
  on the new memory, and in strict mode retries the distillation once
  before giving up (item-level failure, the loop stays healthy).
  `memory_search` gains scalar equality filters on `details.<key>`
  (e.g. `{"scope":"billing"}`); `memory_list`, `memory_search` and
  `memory_export` project `details` back as plain JSON. Evidence (08/11,
  SurrealDB 4.0.0, live scratch DB): details survive the SCHEMAFULL
  FLEXIBLE roundtrip and the filtered search returns only the scoped row
  (live memory estate 13/13 green). Tests: ibis-search 121/121, ibis-core
  54/54, ibis-optimization 25/25, ibis-server 61/61; clippy
  `-D warnings` green.
- **feat(search): deterministic symbol-variant query expansion (A4 ddofds)** -
  `ask_project` embeds a second, expanded query variant when linked symbols
  resolve: the variant is the literal query plus the reunited CamelCase
  identifier tokens (lowercase) and the linked symbol names appended
  (case-insensitive dedup, cap 20). The vector channels run one pass per
  embedding and merge per row with `score = max(passes)` (variant-only rows
  join the channel, one entry per id); lexical channels keep the literal
  query. No linked symbols = no second embedding (zero-cost fast path), a
  variant-embedding failure degrades to the primary pass (fail-open), and
  the extra embedding is billed on `system:search_vector`. Config
  `search.query_expansion = "off" | "symbol_variant"` (default
  `symbol_variant`; unknown values warn and fall back to the default).
  Eval harness: `ibis eval retrieval --query-expansion off|symbol_variant`
  plus a `query_expansion` field in the JSON report; the golden estate
  seeds a `symbol` row and the dataset gains `r21_symbol_variant` (21
  cases).
- **feat(search): A4 follow-up - fuzzy symbol linking + at-ref inheritance** -
  symbol linking is no longer exact-match only: a bounded fuzzy pass
  (lowercase-name containment; a symbol links when it covers at least two
  query tokens or one token of >= 8 chars, deterministic coverage/length
  ranking, fuzzy tail capped at 5) lets "price calculator" link
  `PriceCalculatorService` while single short-token hits stay out; exact
  matches come first and the merged list is capped at 20 for both the
  entity-link boost and the expansion. `ask_project_at_ref` now inherits
  the expansion on its semantic channels (claims, commit_chunk, reasoning,
  code - one pass per embedding with `score = max(passes)`), while the
  exact-path branch runs once and stays literal. Evidence (08/11,
  SurrealDB 4.0.0, offline and Ollama): off/on parity - offline MRR 0.952 /
  recall@5 0.976, Ollama MRR 0.952 / recall@5 1.0, 21/21 ok; the live cost
  counter proves the fuzzy link fires (mismatch query "price calculator
  tier rounding rules": 13 vs 33 tokens = primary 13 + variant 20 with
  `pricecalculatorservice` appended). Tests: ibis-search 86/86 (fuzzy
  ranking/merge, at-ref double pass + off mode), live_memory_estate 12/12.
- **feat(search): optional post-fusion reranker (A3 ddofds)** -
  `search.rerank = "off" | "local"` (default `off`): after the
  multi-signal boost, the top `min(board, 30, search.candidates)` hits get
  one local-first scoring call (`bulk_local` hint, temp 0.0, ~512 output
  tokens, ~300-rune excerpts, byte-stable instructions → context → query
  last) returning a JSON `[{index, score}]` array (tolerant parse:
  markdown fences, truncated arrays salvaged per object, out-of-range
  indexes dropped, duplicate indexes first-wins, scores clamped 0..1).
  The fused score becomes `base_norm*0.4 + llm*0.6` (a blend, not a
  replacement; unscored hits keep their pre-rerank order on the shared
  normalized scale, ties break by id) and the turn is billed on
  `system:search_rerank`. Fail-open: a small board (≤5 hits), a
  non-functional provider, an AI error (`ContextOnly` included) or an
  unparsable response keep the fused order with a warn; the at-ref path
  never reranks in v1 (claim_file floor). Eval harness:
  `ibis eval retrieval --rerank off|local [--rerank-model <model>]` plus a
  `rerank` field in the JSON report; with the ollama embedder the local
  chat model serves the scoring pass. Evidence (08/11, SurrealDB 4.0.0,
  21-case golden set): offline off/on parity 0.952/0.976/1.0 (21/21,
  identical per-case ranks — fail-open verified); ollama with
  `granite4.1:3b` as judge MRR 0.929 / recall@5 0.976 vs 0.952/1.0 off
  (one case rank 1→2) — no gain on the saturated set with a 3B judge, so
  the default stays `off`. Tests: ibis-search 107/107, ibis-core 53/53,
  ibis-server 61/61.

- **feat(optimization): duplicate-lookup threshold + deterministic title
  match (C9)** — ddofds fase 1: consolidation duplicate candidates scoring
  below `ai.consolidation.dup_similarity_min` (default `0.80`, clamped to
  [0.0, 1.0]) are dropped before the distillation prompt (embedding-less
  rows score 0.0 and drop too; zero-candidate observations still distill,
  with `POSSIBLE DUPLICATES: []`). Observations whose normalized title
  equals a candidate's (lowercase, trimmed, path separators → spaces,
  whitespace collapsed, trailing sentence punctuation stripped; the
  observation title falls back to the first content line, the claim-store
  convention) merge deterministically with no
  AI call, through the same persist flow as an LLM merge. Governance
  untouched (personal/team scoping still binds `$dup_owner`).

- **feat(server): personal claims mode env override** - F4-A5 prerequisite
  (F4 §B.7): the runtime honors `IBIS_CLAIMS_PERSONAL_MODE` as the highest
  priority override for `memory.git_store.personal_claims` (`db_only` /
  `stub` / `in_repo`, case- and whitespace-tolerant; junk values are warned
  on stderr and ignored so the config choice survives). This is the channel
  the VSIX knob `ibis.claims.personalMode` uses to reach spawned children
  and daemons started via the extension.
- **feat(server): workstream browse (memory_workstreams, list filter)** -
  F4-A3 (F4 §A.3): `memory_list` gains an optional `workstream` arg (name or
  id) that filters rows through the `part_of_workstream` edge (`in` =
  memory, `out` = workstream — edge direction pinned by unit test). Names
  resolve via a bound case-insensitive lookup, explicit ids pass through
  normalized and table-checked; an unknown name errors instead of silently
  returning zero rows. New read-only tool `memory_workstreams` (no args →
  `{id, name, status, current_count}` rows ordered by most recently touched
  — touched = max member `updated_at` through the edge, superseded members
  included; counts honor the caller's visibility and the same currentness
  predicate as the tree's `current` browse). The `workstream` table declares
  its browse fields (`name`/`status`/`created_at`/`updated_at` — the table
  shipped fieldless as an Axon-like placeholder; additive `IF NOT EXISTS`
  DDL). Tool surface 57 → 58: contract
  tests, read-only annotation set, tools/list gates and the discovery
  fixture updated together (D15 lockstep); smoke-mcp read-only set gains
  `memory_list` (stale since `6447058` made it read-only) and
  `memory_workstreams`.
- **feat(server): status all marker for memory_list and memory_search** -
  F4-A2 prerequisite (F4 §A.2): the "explicit empty/all marker" the design
  references did not exist server-side — `memory_search` defaulted an empty
  `status` to current and exact-matched any other value (an `all` marker
  would have silently returned zero rows). `memory_list` / `memory_search`
  now accept `status: "all"` (case- and whitespace-tolerant) as "no status
  constraint": the status predicate is dropped entirely, so superseded /
  archived / stale rows surface for the memory-tree `all` browse.
  Registry param descriptions updated and the discovery fixture regenerated
  (D15 lockstep); unit tests pin the SQL shape for both tools.
- **feat(deploy): team server compose and runbook** - F4-B4: the official
  team-server packaging (`deploy/Dockerfile` + `deploy/docker-compose.yml`)
  and the runbook (`docs/team_server.md`, F4 §B.3). The image builds `ibis`
  from source and ships the pinned sidecars beside it — SurrealDB `v3.3.5`
  (the release tarball the runtime's own installer fetches; same version the
  CI retrieval-eval job pins) and ast-grep `0.51.1` — with
  `DB_AUTO_UPDATE=false` so the runtime never probes GitHub at boot;
  non-root uid 10001, `/data` volume for the
  surrealkv file + sidecar ledger, healthcheck on the discovery endpoint,
  `restart: unless-stopped` owning sidecar recovery where kernel job-object
  semantics do not apply. Default command is the §B.5 team recommendation
  (`serve --team --bind 0.0.0.0 --data-dir /data/ibis-team.db
  --consolidate`); the runbook documents the banner, both install paths
  (compose and systemd/NSSM with absolute data dirs), actor-identity
  semantics (loopback-only header trust, `actor` argument fallback for LAN
  clients), client onboarding (VSIX attach, Cursor/Claude Desktop, plugin
  http variant), consolidation ownership, backup/restore/upgrade and the
  R7 verification checklist. GHCR publishing stays deferred (§3.6).
- **feat(daemon): consolidation loop owned by the daemon** - F4-B3: the
  consolidation backlog is drained by the long-lived runtime, never by client
  surfaces (T3: one runtime owns consolidation, so duplicate-supersede
  disappears with the single-runtime topology). Opt-in only: `--consolidate`
  on the server or `ai.consolidation.enabled` in config.json (off by default
  locally; the team runbook will recommend ON — `interval_secs` tunes the
  cadence, 60s floor, default 1h). The loop discovers in the store the
  projects that still hold `current` observations (team clients can capture
  for repos unknown to the server config) and runs one `consolidate_loop`
  pass per project — first tick at startup, then on the cadence; passes are
  strictly sequential and stop with the daemon shutdown; stdio plugin/IDE-host
  children never start it. The weekly `memory_consolidate` automation stays
  the explicit human trigger.
- **fix(server): daemon stop handle carries a query right** - `stop_process_raw`
  opened its handle with `TERMINATE | SYNCHRONIZE` only: `GetExitCodeProcess`
  fails without a query right, the zero-initialized exit code reads as
  "already exited" and the D10 grace loop returned before any kill — a live
  CTRL_BREAK-ignoring process survived `stop` with `Ok(())`. Masked whenever
  a console is shared (the CTRL_BREAK path kills the child for real), latent
  for stubborn console-attached processes; caught by the F4-B1 sidecar-ledger
  probe on its specular terminate path. `PROCESS_QUERY_LIMITED_INFORMATION`
  added to the mask; regression test pins the exit-code contract through the
  exact stop mask.
- **feat(runtime): sidecar reconciliation at startup (layer 3)** - F4-B1: a
  per-sidecar ledger (`sidecar_ledger.json` beside the SurrealDB data file)
  records pid + process start-time + port + owner identity at spawn time;
  before a new embedded instance starts, the ledger is reconciled — dead
  entries are pruned, entries with a live owner are kept (attach tolerance
  for sibling runtimes), and entries whose owner ibis is gone are
  **terminated** (CTRL_BREAK→TerminateProcess on Windows with the query
  right that keeps `GetExitCodeProcess` honest; SIGTERM→SIGKILL on the
  process group on unix, grandchildren included). PID reuse is excluded by
  the start-time comparison (Windows FILETIME, Linux `/proc` starttime;
  macOS degrades to `kill(pid,0)`, residual documented). The entry is
  registered only for a child confirmed alive and removed after a
  successful graceful stop. e2e: real stale-instance test (`IBIS_SURREAL_BIN`)
  — owner crash simulated on the ledger, restart terminates the stale
  instance and comes up clean on the same data file and port; portable
  sleeper-based tests cover the stale/foreign-live/prune paths.
  Finding (follow-up, not fixed here): `daemon.rs` `stop_process_raw` opens
  its handle without a query right — same `GetExitCodeProcess` failure
  shape, so the D10 grace loop can read a live process as exited; masked
  when a console is shared (the CTRL_BREAK path), latent for pipe children.
- **fix(plugin): agent tool refs in the Copilot-qualified format** - the
  forensics/curator agent frontmatter used the Claude-Code style
  (`mcp__ibis__*`): VS Code converts plugin agents and silently ignores
  unknown tool names, so both agents started with zero tools (the forensics
  finding honestly reported "tool_search found no Ibis tools"). Tools now
  use the qualified `<server>/<tool>` references and the forensics body
  keeps narration minimal before the Finding/Evidence/Confidence block.
  Verified live: read-only forensics run returning real evidence from the
  graph (`load_session_context` → `memory_search` → `why_changed` →
  `ask_project`, no mutating tools).
- **feat(vscode): 1.0.11 — Quick Actions view in the Ibis container** - the
  activity-bar container gains a second view, **Quick Actions**, next to
  Memory: one-click access to Extension Settings, the runtime's own
  Settings UI, Status, Show Output and the Get Started walkthrough (new
  `ibis.openWalkthrough` deep link) — owner request 03/11 ("shortcut alle
  impostazioni e varie altre cose" accanto alle memorie). Native tree, no
  webview.
- **fix(vscode): 1.0.10 — walkthrough ships valid step media** - the four
  onboarding steps carried inline markdown in a top-level `markdown` key,
  but the `walkthroughs` schema requires a `media` per step
  (`{ image, altText }` or `{ markdown: <path> }`): without it VS Code
  dropped the whole walkthrough and "Get Started with Ibis Assistant"
  never appeared (Open Walkthrough empty; Parte A smoke checked manifest
  structure only, not VS Code acceptance). Content moved to
  `walkthrough/*.md` files referenced by `media.markdown`, `command:`
  links preserved; `1.1.0` stays reserved for F4 so the bump is patch.
- **refactor(vscode): 1.0.9 — expand-all button removed** - the custom
  expand-all title button is dropped (owner decision 03/11): VS Code custom
  views have no standard expand-all surface and no programmatic collapse,
  so the button was a non-standard hack that misbehaved. With the 1.0.8
  activation preload the kind badges are visible on a virgin tree and the
  built-in collapse-all stays the only tree-level toggle.
- **feat(vscode): 1.0.8 — counts preloaded at activation, expand-all fixed** -
  the memory tree now preloads all eight kind counts at activation (~8
  parallel `memory_list`, ms-scale, right after the pre-warm session is
  ready): the badges are visible on a virgin tree before any expansion, so
  virgin/collapsed/expanded kinds behave uniformly (owner decision 03/11).
  The expand-all command re-resolves the root nodes at every step (any
  reveal can re-render and invalidate previous instances) and logs each
  reveal outcome, instead of silently swallowing failures — the 1.0.7 loop
  iterated stale nodes and did nothing.
- **feat(vscode): 1.0.7 — tree updates after capture, expand-all button** -
  Remember Selection/File (and the Remember command) now refresh the memory
  tree automatically after a successful `memory_add` (counts + entries,
  ~400ms cycle — no manual refresh needed), and the view title gains an
  **Expand All** button (`$(expand-all)`, `ibis.memory.expandAll`) next to
  collapse-all: VS Code custom views ship collapse-only, the new command
  reveals and expands every kind root. Both from owner feedback during the
  R3.4 verification run.
- **fix(ide-host): parallel tool calls on one session lost their replies
  (VSIX 1.0.6)** - `StdioSession.wake()` consumed the whole waiter list on
  every reply: checks whose id wasn't in that reply were dropped and never
  re-registered, so any call racing another on the same persistent session
  waited out its full timeout even though the runtime had answered
  (surfaced by the 1.0.5 refresh — 8 parallel `memory_list` count fetches
  returned to the caller as 7× 60s timeouts, "refresh cycle complete in
  60410ms"; sequential calls never hit it, one waiter at a time). Waiters
  now stay registered until they resolve or fail; new `session_test` case
  pins the parallel multiplexing (4/4).
- **feat(vscode): 1.0.5 — refresh updates collapsed-kind counts** - the
  memory-tree refresh cycle now pre-fetches the entry count of **all eight
  kinds** (collapsed parents included — owner decision 03/11: ~8 parallel
  `memory_list`, a few ms) before the re-render, so the badges stay
  truthful at a glance even for kinds nobody expanded; expanded kinds
  re-fetch through the render fire as before, and a failed kind fetch
  keeps its last known count.
- **feat(vscode): 1.0.4 — ui-test instrumentation** - every Output-channel
  line is mirrored to `%LOCALAPPDATA%\ibis\ui-tests\output-channel.log`
  (boot-delimited), closing the evidence gap that lost the S1.3 run's
  channel numbers; the memory tree logs per-fetch timing
  (`memory tree: kind=X via memory_list in Nms, M entries`, the search
  variant, detail expand with chain length, refresh requested/complete) so
  cold/warm and refresh outcomes are readable from the file instead of a
  stopwatch; Remember Selection/File lines carry the full `source_hash`
  for provenance verification. Runtime side (separate commit): per-call
  completion lines (`MCP Tool Done: <name> ok|is_error|ERROR in <elapsed>`)
  and a rejection line when dynamic tool discovery hides a called tool.
- **fix(ai): usage-flush batch test is load-independent** -
  `usage_flush_batches_updates` tied its assertion to wall-clock time (50
  sequential embeds had to finish within ~1s to stay under the `< 10` save
  bound); under parallel test load the embed window stretches and every
  100ms flusher tick that finds fresh usage saves once (missed-tick
  catch-up included), so the test failed non-deterministically (verified on
  a clean tree, ~1 run in 2). The bound is now derived from the measured
  embed window (`loop_ms/100 + 5`, covering the 250ms tail and the stop
  flush) with a `>= 1` flush guard: the pinned invariant is coalescing
  (per-call persistence would give ~50 saves), not an absolute cadence.
- **chore(search): S1.4 — search timing demoted to debug, list/expand timed** -
  the S1.3 measurement instrumentation on `memory_search` (start / embedded /
  querying db / db query returned / rows / boosting / linked_symbols / done)
  moves `info`→`debug`: invisible at the default INFO log level, back on
  demand with `log_level DEBUG` (verdict landed, numbers registered in the
  S1.3 analysis). `memory_list` and `memory_expand` — the memory-tree
  phrase-B/C paths, previously silent in `plugin.log` — now emit
  `memory_list: done in … entries=N` and `memory_expand: done in … chain=N`
  at `info`, closing the evidence-parity gap (S1.3 analysis §6.3) for the
  next owner run.
- **feat(vsix): 1.0.3 — runtime pre-warm at activation** - `activate()` now
  fires a fire-and-forget pre-warm: the persistent ide-host session child is
  spawned, the MCP handshake paid, and one cheap read-only call issued while
  VS Code starts up, so the plugin boot tax (SurrealDB sidecar 1–4s + checks
  + probes; up to ~17s with Ollama down) no longer lands on the first
  memory-tree interaction (S1.3 cold target, owner decision 03/11: option
  1). The null call is a `memory_list` in the tree's phrase-B shape — 1.0.2
  used `ticket_get_capabilities`, which dynamic tool discovery rejects when
  ticketing is unconfigured (owner verification run: "pre-warm failed after
  14944ms"; the boot was still paid by the handshake, but the readiness
  evidence line was lost). Evidence lands in the Output channel (`pre-warm:
  runtime session ready in Nms`); the first real interaction reuses the same
  warm session (same backend identity).

- **feat(search): RRF channel fusion behind `search.fusion` (A2 ddofds)** -
  `ask_project` merges the four channels by per-channel rank with Reciprocal
  Rank Fusion (`rrf_fuse`, k=60, cross-channel contributions sum) instead of
  the fixed-weight additive blend when `search.fusion = "rrf"`; the legacy
  additive path stays the default (safe rollout) and is byte-for-byte pinned
  by the existing unit tests. In RRF mode the "is current" bonus becomes a
  constant epsilon applied after fusion (no longer a fraction of the cosine
  score) and ties break deterministically by record id. Unknown config values
  log a warning and resolve to additive. Validation harness:
  `ibis eval retrieval --fusion additive|rrf` (flag + `fusion` field in the
  JSON report). Evidence
  (`docs/planning/2026-11-03-a2-rrf-validation.md`): parity with the additive
  baseline on the offline embedder (MRR 0.917 / recall@5 0.958 / recall@15
  1.0) and a real-embedder (Ollama) regression (MRR 0.875 / recall@5 0.958 —
  rank-only fusion loses the cosine margin, the documented RRF tradeoff), so
  the default is NOT flipped; an owner decision is logged in the master work
  queue (WQ-5). A1 baseline now also measured with the real embedder
  (additive: MRR 0.917 / recall@5 1.0 / recall@15 1.0).
- **feat(vsix): 1.0.1 — memory tree parent count + refresh feedback** - the
  memory tree parent (a kind or the search root) now shows a **count of the
  loaded entries** as its description (`N+` when the fetch hits the list
  cap); the parent row re-renders only when the count label actually changes
  (convergent fire guard — an unconditional element-scoped fire from
  `getChildren` would refetch an expanded node forever). The view-title
  refresh button shows a **spinner in the view title** while the re-fetch
  cycle runs (before: the refetch happened silently and looked like a dead
  button). Debug builds iterated as `1.1.0→1.1.2` with throwaway timing
  instrumentation during the S1.3 session; the instrumentation is removed in
  this build and the debug-build numbering moves to patch bumps (`1.0.x`),
  keeping `1.1.0` reserved for F4. Supporting artifacts for the R3.3 closure:
  `scripts/seed-memory-r33.mjs` (seeds 3 team memories into the real plugin
  data dir through the same spawn contract the VSIX uses and times
  `memory_search` AND `memory_list` — the phrase-B call shape), the
  failure-first owner runbook
  `docs/planning/2026-11-03-r33-closure-runbook.md` and the S1.3 timing
  analysis `docs/planning/2026-11-03-s13-timing-analysis.md`.
- **feat(ide-host): persistent stdio MCP sessions for the VSIX** - every
  spawn-mode tool call paid a full child boot (workspace bind + embedded
  SurrealDB sidecar) and tore it down right after the reply, so each tree
  expansion / search / detail / Remember stayed multi-second even after the
  `memory_list` and embed-pipeline fixes; tool calls now share one
  initialized child per backend identity (multiplexed request ids, idle
  self-close after 120s via `IBIS_MCP_SESSION_IDLE_MS`, one clean retry when
  a child died between calls, late replies for timed-out ids discarded).
  `keepAliveMs` keeps the legacy one-shot path for the ephemeral settings UI;
  `disposeMcpSessions()` runs on `ibis.runtime.*` config changes and on
  extension dispose. New `ide-host/src/session_test.mjs` (reuse,
  dispose-respawn, dead-child retry) wired into CI.
- **fix(ai): embed cache clears never lose a requested embedding** - the
  batch tail read every input back from the cache with an `expect`, so a
  concurrent batch's wholesale clear (cap 1024) could wipe a just-computed
  entry and panic the caller; fetched embeddings now travel by value
  (`fetch_embeddings` returns the pairs), hits are read in the same lock
  that decides the stragglers, and entries the clear already wiped join one
  bounded re-fetch instead of panicking (stress test with cap 4).

- **fix(search): `memory_search` no longer panics when limit exceeds the
  fetch cap** - `(limit * 3).clamp(limit, 45)` panicked with `min > max` when
  the IDE memory tree sent `limit=50`, killing the handler task and hanging
  the MCP call until the client timeout; the clamp now never drops below the
  requested limit (`(limit * 3).min(45).max(limit)`), regression tests pin
  both directions (50 → `LIMIT 50`, 5 → `LIMIT 15`).
- **feat(server): panics land in the log file and tool calls fail fast** -
  `install_panic_hook` routes panics through `tracing` (payload, thread,
  location, forced backtrace) so stdio/plugin runs record them in the log
  file instead of an unread stderr; `tools/call` dispatch wraps the router in
  `catch_unwind` and returns an `isError` result carrying the panic payload
  instead of leaving the request hanging.
- **feat(server): `memory_list` MCP tool** - embedding-free metadata browse
  (kind/status/visibility filters, most recent first) backing the memory tree
  kind nodes; tool surface is now 57 (contract tests, read-only annotation
  set and discovery fixture updated).
- **feat(ai): local embed pipeline guards** - `keep_alive` on `/api/embed`
  (default `"30m"`, `IBIS_OLLAMA_KEEP_ALIVE` override; a cold model reload
  costs ~4s and the API parameter overrides the server `OLLAMA_KEEP_ALIVE`),
  in-process query-embedding cache (cap 1024) and a process-wide FIFO
  queue/limiter (default 1 permit, `IBIS_OLLAMA_EMBED_CONCURRENCY`) that
  removes the concurrent-request transport failures observed on the AMD/ROCm
  Ollama bundle (`OLLAMA_MAX_QUEUE` was never the cause: those were
  connection-level errors, not 503s).
- **feat(vscode): instant memory tree + structured status** - kind nodes
  browse via `memory_list` (~2 ms, no embedding) instead of one semantic
  search per kind (8 concurrent Ollama embeds at ~4s, source of the
  "ollama API request failed" errors); the Status toast shows the compact
  summary with **Details**/**Open Settings** actions while the full
  structured report lands in the output channel (the toast cannot render
  line breaks).
- **chore(vscode): activity bar icon refresh** - pre-existing uncommitted
  asset swap committed with the rest of the pending work.
- **docs: memory layer tool table + local embedding pipeline** -
  `memory_list` documented in `docs/memory_layer.md`; the Ollama embed guards
  (keep_alive / cache / queue, env overrides) documented in
  `docs/ai_and_settings.md`.
- **chore(ui-test): SendKeys driver (Parte B)** - `scripts/ui-test/keys.mjs`
  drives deterministic palette/tree/chat flows for the R3/R4 computer-use
  pack (window activate via WScript.Shell, clipboard paste, optional wait).

- **build(vscode): oidc publishing, open vsx and mcp registry listing** (F1.6)
  — manual `publish-vscode.yml` workflow (dispatch toggles per target): VSIX
  packaging, VS Marketplace publish via OIDC trusted publishing (`id-token:
  write`), Open VSX via `ovsx` + `OPEN_VSX_TOKEN` secret, MCP registry listing
  via `mcp-publisher` GitHub OIDC from root `server.json`
  (`io.github.fatterdev/ibis`, loopback Streamable HTTP personal runtime);
  `vscode:mcp/install` badge in the VSIX README.
- **feat(plugin): marketplace and workspace recommendations** (F2.6) —
  `marketplace/` scaffold pushed later as the `fatterdev/ibis-marketplace`
  repo (owner action): Claude-Code-compatible `marketplace.json` listing the
  `ibis` plugin from `fatterdev/ibis-assistant@plugin` (single source of
  truth), install badge `vscode://chat-plugin/install`, and the team
  `.github/copilot/settings.json` snippet. F2.1–F2.5 were already satisfied
  by the migrated plugin scaffold (plugin.json/mcp.json, 5 skills, session
  hooks, forensics/curator agents, ingest/consolidate automations).
- **fix(plugin): conditional agent-stop capture reminder** — verified the hook
  scripts against the Copilot hooks reference: `sessionStart` consumes only
  `additionalContext` (output cleaned of ignored keys), while `agentStop`
  consumes **only** the stop decision (`decision: "block"` + `reason`) — the
  previous `additionalContext` reminder was silently dropped. `agent-stop.mjs`
  now forces exactly one continuation (`stop_hook_active` guard) only when the
  turn did editing work (`Write`/`Edit`/… signals in the transcript tail)
  without any `capture_observation`/`memory_add`; otherwise `{}` (fail-open,
  never blocks blindly). New `scripts/smoke-plugin.mjs` (Parte A R3/R4):
  26 checks on plugin scaffold, hook contract, VSIX contributions and
  distribution manifests — 26/26 PASS.
- **docs: review r3/r4 checklist** — `docs/planning/review-r3r4-checklist.md`:
  gate runbook for the VSIX (install, status bar, tree view, remember with
  provenance, chat instruction, walkthrough, MCP provider) and the plugin
  (install from source, skills, MCP server, hooks, agents, automations),
  plus the publish-gate steps (②③⑤, workflow dispatch, marketplace push).
- **chore(evals): computer-use ui test runner for r3/r4** —
  `scripts/ui-test/` (tasks.json + `run-ui-tests.mjs` + README): machine
  readable task pack (R3.1–R3.8, P4.1–P4.6) driven by paste-ready prompts for
  UI-TARS Desktop (installed via winget, `ByteDance.UI-TARS` 0.2.4), with
  evidence runs under `artifacts/ui-tests/` (gitignored) and
  results.json/results.md collection — Parte B of the R3/R4 checklist can now
  be executed (and evidenced) by a GUI agent instead of hand-only clicks.

## [0.2.0] — 2026-10-30

- **chore(release): runtime 0.2.0** - workspace version `0.1.0` -> `0.2.0`
  (Fase 0 complete; gate R1 29/10, gate R2 30/10). The VSIX stays `1.0.0`
  until first publish, the agent plugin stays `0.1.0`.

- **fix(server): batch-manager pending rows decode record ids** - the
  `BatchManager` pending chunk/commit projections typed the `id` column as a
  string while SurrealDB returns native record ids, so every 10s poll failed
  with `Expected string, got record` once ingest produced pending rows
  (plugin.log error loop). The rows now decode `Option<RecordId>` and
  normalize via `record_id_to_plain` (Go `CoerceRecordID` parity); regression
  tests pin chunk/commit decode and the write-guard round-trip, and document
  that driver `to_sql` renders string keys backticked while the project
  canonical form comes from `format_record`. Verify: `cargo test -p
  ibis-server` green, `clippy -D warnings` clean.

- **test: gate R2 closed with the MCP protocol smoke and review checklist** -
  `scripts/smoke-mcp.mjs` drives the real `ibis` binary over stdio and
  verifies the whole F0 surface in one run (handshake, F0.2 annotations with
  the exact read-only set, F0.3 prompts + argument completions, F0.4
  resources/templates/live updates, F0.5 sampling round-trip, F0.7 MCP App
  resource + `_meta.ui` + guaranteed text fallback): 23/23 PASS against
  `target/debug` and `dist`. Owner-side smoke in VS Code 1.144 evidenced in
  `docs/planning/review-r2-checklist.md`: zero confirmations on read-only
  tools, `/ibis.*` prompts in chat, resources in Add Context, sampling served
  by the chat model (`chat.mcp.serverSampling` authorized; 15 runtime
  rule-generation requests answered by `copilot/auto`), Memory Curator app
  rendered inline with the text fallback. Non-blocking findings recorded:
  VS Code renders prompt-argument completions without suggestions (protocol
  verified), AI-generated sg rules declare non-built-in `language: markdown`
  (ingest-lane quality, D-CLAIMS candidate).

- **fix: post-revert release workflow, vsix extension id and docs alignment** -
  `.github/workflows/release.yml` now packages the actual `ibis` (`ibis.exe`)
  and `mcp-bridge` (`mcp-bridge.exe`) binaries per target with `set -euo
  pipefail` instead of silently skipping a non-existent `ibis-assistant*`
  binary; `vscode-extension/extension.js` fixes `EXTENSION_ID` from
  `fatterdev.ibis` to `fatterdev.ibis-assistant` (so **Ibis Assistant: Open
  Extension Settings (VS Code)** filters `@ext:fatterdev.ibis-assistant`) and
  aligns command UI titles; `vscode-extension/README.md`,
  `vscode-extension/CHANGELOG.md`, `cursor-plugin/*` and `docs/planning/*`
  fix leftover `Threski Studio`, `MIT`, `master`-branch and Go-binary
  references; `.gitignore` ignores local `.cursor/` and `.r2-smoke-data/`.

- **refactor!: revert rebrand to ibis assistant** - the product naming reverts
  to **Ibis Assistant** (owner decision 30/10/2026): crates `threski-*` ->
  `ibis-*` (`mcp-bridge` unchanged), env `THRESKI_*` -> `IBIS_*`, resource
  scheme `threski://` -> `ibis://`, binary `ibis` (short), data dir
  `%LOCALAPPDATA%\ibis`, VSIX `fatterdev.ibis-assistant` with settings
  `ibis.*` and commands "Ibis Assistant: *", ide-host `@ibis/ide-host`
  (clientInfo `ibis-ide-host/1.0.0`), agent plugin `ibis` with the short
  skills (`/ibis usage`, ...), MCP label "Ibis" (`/ibis <prompt>`), MCP App
  "Ibis Assistant Memory Curator" (`ui://ibis/memory-curator`). The retired
  `threski://` scheme remains only as the foreign-scheme example in the
  resource-parse test; *Threskiornis aethiopicus* stays in the lore (the
  bird's genus). All F0.2-F0.7 features and this session's fixes carry over
  unchanged (mechanical rename). Tool: `scripts/migrate/rename-back-ibis.ps1`
  (in-place inverse of the F0.1 migration); historical documents
  (CHANGELOG, PLAN, migrate scripts) keep the threski-era record. Verify:
  `cargo test` green, `cargo xtask dist` -> `ibis.exe`, `vsce package` ->
  `ibis-assistant-1.0.0.vsix`, ide-host framing test, live stdio handshake
  (`ibis -mode stdio -runtime-mode plugin` answers `id=1`).

- **feat(naming): short /threski slash names across plugin and vsix** - the
  agent plugin id drops from `threski-studio` to `threski` and the five
  skills drop the `threski-` prefix (`usage`, `readiness`, `status`,
  `remember`, `set-working-state`), so VS Code renders them as
  `/threski usage`, `/threski status`, … instead of the doubled
  `/threski-studio threski-usage`; the duplicate `commands/threski-status.md`
  and `commands/threski-remember.md` are removed (the skills are the single
  slash surface, same names and descriptions). The VSIX MCP server label
  becomes `Threski` (naming map), so MCP prompts surface as short
  `/threski <prompt>` entries. The `sessionStart` hook fixes a leftover
  "Ibis Studio Status" reference; Track D profiles and docs follow the new
  skill paths. Verify: plugin.json/mcp.json/profiles.json parse, hook
  scripts run and emit `source: threski`, `vsce package` green.
- **fix(cli): accept go-style single-dash flags for ide spawns** - the spawn
  contract used by every IDE surface (ide-host, the VSIX MCP provider,
  `plugin/mcp.json`, `cursor-plugin/mcp.json`, evaluation profiles) passes
  Go-flavored long flags (`threski -mode stdio -runtime-mode plugin`), which
  clap rejected with a usage error and exit code 2 - the child died before
  the MCP `initialize` response ("child exited before MCP response id=1").
  The server launcher now normalizes the known server long flags from the
  single-dash spelling (and `-flag=value`) to clap's form before parsing;
  unknown dashed values pass through untouched. Verify: flag-parity unit
  tests (exact IDE spawn vectors, equals/double-dash forms, all nine flags),
  live stdio handshake with `-mode stdio -runtime-mode plugin` answering
  `id=1`.

- **feat(server): memory curator mcp app with text fallback** - the MCP App
  "Threski Studio Memory Curator" (SEP-1865, extension
  `io.modelcontextprotocol/ui`): the httpserver embeds a self-contained app
  document and serves it as the `ui://threski/memory-curator` resource with
  MIME `text/html;profile=mcp-app` and loopback-only CSP (the document
  carries the same policy as a meta tag and as `_meta.ui.csp` metadata; the
  app talks to the host through the MCP Apps postMessage bridge -
  `ui/initialize`, `ui/notifications/tool-input`, `ui/notifications/tool-result`
  - and never to the network). `memory_search`, `memory_expand` and
  `memory_add` now link the app on both layers: the tool objects declare
  `_meta.ui.resourceUri` (host-side prefetch) and their successful results
  carry the same `_meta` key, while the textual output stays untouched and
  guaranteed - hosts without MCP Apps support simply ignore the metadata and
  render the text (error results never carry the linkage). The app itself
  degrades to a static description panel when the bridge handshake never
  completes. Verify: F0.7 protocol gate over the in-memory duplex (listed
  with app MIME + CSP metadata, readable document, foreign `ui://` stays an
  unknown resource, curator linkage on exactly the three memory tools),
  unit gates for the CSP pinning and the text-fallback wire shapes,
  `cargo test` green.

- **feat(server): dynamic tool discovery for unconfigured ticketing** — the
  `ticket_*` group is config-gated on `tools/list`: installs without a
  ticketing provider announce only the 41 core tools, and the `tools`
  capability now advertises `listChanged`. Calling a hidden tool answers with
  a protocol error naming the fix (`ticketing is not configured — add a
  provider to config/ticketing_config.json`) instead of a bare "tool not
  found"; `tools/get`-style lookups (the Streamable HTTP `Mcp-Param-*`
  validation) treat hidden tools as absent. The ticketing service is now
  hot-reloadable (interior-mutable config/provider set): a config change —
  the `settings_apply` MCP tool or a settings UI POST — re-reads
  `config/ticketing_config.json`, swaps the live provider set and, when the
  visibility gate flips, broadcasts `notifications/tools/list_changed` to
  every initialized session (registered on `initialized`, dead peers pruned
  on failed delivery); 2026-07-28 discover clients rely on the `ttl_ms: 0`
  cache hint and simply re-list. Verify: F0.6 protocol gate over the
  in-memory duplex (closed/open gate tool lists, hidden-call error, flip
  broadcast with re-list), e2e plugin handshake asserts the 41-tool surface,
  `cargo test` green.
- **feat(ai): reasoning via mcp sampling with lm-bridge fallback** — the
  runtime reasons through the MCP client's own model: the new
  `mcp_sampling` provider sends `sampling/createMessage` on the current
  session (`SamplingSessionRegistry` — tool dispatch attaches the client
  peer, clients that declared the `sampling` capability answer). New
  `ai.reasoning.provider` values `ide_sampling`/`mcp_sampling` assemble the
  ordered fallback chain `sampling → lm_bridge → ollama`
  (`FallbackChain`): legs that are down (no sampling-capable client, dead
  `THRESKI_LM_BRIDGE_URL`, no Ollama daemon) are skipped, failures fold
  into one joined error, and `context_only_fallback` still degrades to the
  context-only pack. In plugin runtime mode `hybrid`/empty now defaults to
  `ide_sampling` (the IDE is the primary reasoning via); `settings_get`
  reports the effective provider plus `sampling_available`. The IDE LM
  bridge is deprecated but kept working as chain fallback. Verify: unit
  tests for provider mapping and chain ordering, protocol gate over the
  in-memory duplex (sampling-capable client drives the `ask_project`
  agentic lane; a client without the capability degrades to the chain
  error), `cargo test` green.
- **feat(server): memory, rules and tickets as mcp resources (templates +
  live updates)** — `resources/templates/list` with the three F0.4
  templates (`threski://memory/{kind}/{id}`, `threski://rules/{name}`,
  `threski://ticket/{id}`), each read as JSON: a memory returns the
  `memory_expand` projection with the URI kind pinned against the record,
  a rule resolves by title (case-insensitive) or record id through the
  `get_rules` shape, a ticket through the configured providers. Live
  updates: `resources.subscribe` is now advertised and both subscription
  mechanisms are served — legacy `resources/subscribe`/`unsubscribe` peers
  (≤ 2025-11-25) and 2026-07-28 `subscriptions/listen` sinks (registered
  for the accepted URIs, removed on cancellation). Memory mutations
  (`memory_add`/`update`/`delete`/`share`, `store_rule`,
  `set_working_state`, `capture_observation`, `ingest_design_note`) fire
  `notifications/resources/updated` with the exact mutated URI (rules twin
  their `threski://rules/{name}` URI) on the transport notification lane;
  fires are best-effort and never fail the tool result. Protocol gate:
  capability, template table, degraded reads and both subscription flows
  over the in-memory duplex.
- **feat(server): mcp prompts (/threski.*)** — `prompts/list` + `prompts/get`
  with five session-contract prompts (`readiness`, `status`, `why_changed`,
  `blast_radius`, `remember`): each renders a single user message instructing
  exactly which Threski tools to call, with the hygiene rules attached.
  Argument completions (`completion/complete`): static kind/visibility values
  plus config-backed project names; unknown refs degrade to empty. Capability
  advertisement: `prompts` + `completions`.
- **feat(server): read-only tool annotations (readonlyhint, titles)** — every
  one of the 56 MCP tools now declares MCP annotations: a human-readable
  `title` (top-level and inside the annotations) and an explicit
  `readOnlyHint` — `true` for the 22 pure-read tools (never prompt for
  confirmation), `false` for mutators. Completeness test pins the bijection
  with the tool registry and the exact read-only set.

## [0.2.0] — 2026-10-29

### Rebrand: Ibis Assistant → Threski Studio

- **refactor!: rename crates `ibis-*` to `threski-*`** — core, logger, git, db,
  ai, ingest lanes, search, ticketing, repopr, settings, wizard, cli,
  httpserver, server, optimization (`mcp-bridge` and `xtask` unchanged), with
  workspace, fixtures and tests.
- **refactor!: binary, env vars and data dirs to threski** — `threski.exe`,
  `THRESKI_*` environment variables, data dir `%LOCALAPPDATA%\threski\`,
  resource schema `threski://`, MCP server label "Threski".
- **refactor: ide surfaces to threski studio** — `@threski/ide-host`, Cursor
  plugin (`mcp.json`, env, skills/commands `threski-*`), VSIX
  `fatterdev.threski-studio` with `threskiStudio.*` settings and commands
  "Threski Studio: *".
- **docs: rebrand to threski studio with sacred-ibis lore** — README, docs,
  CHANGELOGs and social assets (rebuilt from a new vector source); repo moved
  to `fatterdev/threski-studio`.
- **Breaking (pre-release)** — actor header `X-Ibis-Actor` → `X-Threski-Actor`;
  SurrealDB namespace `ibisassistant` → `threski`; VS Code settings prefix
  `ibis.*` → `threskiStudio.*`. Local data from 0.1.0 must be re-ingested.

## [0.1.0] — Initial release

MCP knowledge graph for real codebases: living project memory on
git/code/tickets/the SurrealDB knowledge graph, polyglot ast-grep ingest with
AI rule synthesis, log analysis that learns structure, git-bound
commit-meaning temporal layer, and plug-and-play single-binary onboarding
(personal / plugin / server runtimes).

- **20 crates**: core, logger, git, db, ai, ingest lanes (code, logs, git,
  redmine, dynamic), search, ticketing (jira/redmine/azure_devops), repopr,
  settings (+web SPA), wizard, cli, httpserver, server (56-tool MCP surface),
  optimization, mcp-bridge, xtask.
- **MCP contract gate**: 56 tools, Streamable HTTP at `/mcp`, no legacy tool
  names on the surface.
- **SurrealDB 3.x-native persistence**: schema-first SCHEMAFULL DDL, typed
  bindings, final-state DDL with no legacy migration code.
- **Polyglot rule packs** for go, py, ts/js, java, kotlin, swift, rust, c,
  cpp, csharp, php, ruby, lua, scala, css/scss, html (+ template hosts) with
  AI-synthesized rule generation for sparse extensions.
- **Windows-first test estate** (786+ tests), `cargo xtask dist` layout gate,
  e2e gate (plugin-mode stdio launch → handshake → roots bind → embedded DB →
  memory tool → clean exit).