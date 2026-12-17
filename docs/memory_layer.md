# Typed memory layer

**Date:** 2026-10-09  
**Status:** Implemented (PR #28); auto-capture WQ-12 T1.5 (2026-11-21)  
**Design:** [superpowers/specs/2026-10-09-memory-absorption-design.md](superpowers/specs/2026-10-09-memory-absorption-design.md)

Operator guide for the sharing-first project memory layer: kinds, visibility, capture, consolidation, Settings viewer, CLI, and optional markdown projection.

**Temporal north star:** typed memory is the team/session “what is true **now** (HEAD)” layer — wall-clock `valid_*`, `status`, supersession, visibility. That is **not** “true at arbitrary git commit R”. Per-commit change meaning (Δ) lives in `commit_chunk` — [commit_meaning_temporal.md](commit_meaning_temporal.md). Proposed git-indexed Σ (`as_of` / `knowledge_diff`) — [superpowers/specs/2026-10-24-git-indexed-world-state.md](superpowers/specs/2026-10-24-git-indexed-world-state.md). Prefer `load_session_context` / `memory_search` for durable HEAD truth; use `ask_project` commit hits and `why_changed` for why/when code changed.

## What it is

SurrealDB remains the **source of truth**. Memories are typed rows on the existing `memory` table (plus `workstream` and `supersedes` / `derived_from` / `part_of_workstream` edges). They are searchable via `ask_project` / `memory_search` with vector + time decay + keyword/entity boosts + graph context. Default ask/session paths require **current** status, open `valid_until`, and **team** visibility (personal only for a trusted actor).

This is **not** a third-party agent-memory product and **not** a SaaS multi-tenant store. Trust boundary is the same as the rest of Ibis: whoever can reach that SurrealDB instance.

## Sharing-first model

| Field | Default | Notes |
|-------|---------|-------|
| `visibility` | `team` | Personal rows are opt-in (`visibility=personal`) |
| `owner` | actor id | Attribution only; not an ACL wall for team rows |
| `status` | `current` | Also `stale`, `superseded`, `archived` |
| `kind` | `fact` | See kinds below |

Actor identity:

- HTTP loopback (`127.0.0.1` / `::1`): `X-Ibis-Actor` header is trusted for personal-memory authorization
- HTTP remote (non-loopback): claimed actor is **ignored** for personal reads/share/update; only `visibility=team` memories are authorized (attribution on new team writes may still use an explicit `actor` arg)
- MCP/stdio (local process): optional `actor` tool argument is trusted

Personal memories are visible only to a **trusted** matching actor; team memories are visible to everyone on the instance. Use `memory_share` to flip personal ↔ team. `memory_export` / `.ibis/memory` projection default to **team** so other owners' personal rows are never dumped.

## Kinds

| Kind | Typical use |
|------|-------------|
| `decision` | Product/architecture choice to keep |
| `fix` | Proven remediation |
| `constraint` / `rule` / `gotcha` | Hard limits and durable guidance |
| `design` | Design notes (`ingest_design_note`) |
| `fact` | General durable note (legacy collaborative writes land here) |
| `working_state` | Latest-wins branch/task scratchpad |
| `observation` | Cheap raw capture; consolidated later |
| `reasoning` | Linked from `save_reasoning_outcome` |

## Agent workflow (do not spam tools)

1. When prior context helps: call **`load_session_context` once** (working state, rules, recent fixes/failures, open decisions).
2. Capture durable items with **`memory_add`** (or IDE **Ibis: Remember** / **Ibis: Set working state**).
3. Call **`capture_observation`** only for a new reusable lesson — not routine tool output.
4. Let **`memory_consolidate`** (local Ollama, extends the RAFT optimizer) distill observations into typed memories and supersede stale ones. Duplicate candidates match the observation visibility (team→team, personal→same-owner personal); personal observations use a `local_only` route hint so content never falls back to cloud.

Legacy tools stay registered and feed the same model:

- `provide_collaborative_memory` → typed `kind=fact` (team)
- `save_reasoning_outcome` → reinforces graph paths + typed `kind=reasoning`

## Automatic capture and distillation (WQ-12)

Capture is automatic by default (`memory.capture.mode="hybrid"`). Every
supported harness calls one line at session stop:

```bash
ibis hook cursor        # Cursor stop command
ibis hook copilot       # Copilot agentStop command
ibis hook claude-code   # Claude Code Stop command
# OpenCode: opencode-plugin/ibis-capture.js
```

The Rust reader normalizes the native transcript into canonical events, redacts
secrets, and writes a bounded digest through **`capture_session_delta`**
(`kind=observation`, `details.capture="session_delta"`, idempotent by
`capture_hash`). In `hybrid` the digest is **always** written; signals only
choose fast-path vs nightly queue. `full` extracts on every digest, `signals`
uses the signals as a gate (opt-in, not the default), and `off` disables
capture. Rollback: `memory.capture.mode="off"`.

The daemon (`ibis run` / `ibis serve --team`) owns the continuous consolidation
loop and distills digests into `decision` / `fix` / `rule` / `constraint` /
`gotcha` rows with evidence. A plugin-only child never starts the loop: after a
successful capture it probes for a daemon — `IBIS_MCP_URL` first, then
`127.0.0.1:<port>` (default 3030), then the documented fallbacks 3030/3031 — and
only when none answers runs one bounded pass (`max_items 5`, 180 s, WQ-10
`consolidation` lease, fail-open). Discovery is loopback-only and bounded
(250 ms per dial, 500 ms total). A non-Ibis listener on a probed port is a safe
false positive: the child only skips its pass (capture is never blocked and no
second pass runs). A reachable daemon keeps sole ownership.

Plugin-only recall/capture (WQ-12 F2): the child publishes a loopback
Streamable HTTP MCP bridge (`mcp-bridge-<pid>.json` in the plugin data dir,
per-process bearer token). `ibis memory session` and `ibis hook <harness>`
probe the daemon first, then the live bridge records, so the recall block and
the stop capture work with **no daemon**. The bridge is loopback-only,
token-protected, fail-open, and opt-out via `IBIS_PLUGIN_BRIDGE=0`; it never
starts the continuous consolidation loop.

Extraction leaves a row in the default durable set only when the
evidence/confidence bar is met; otherwise the row is stored `status=current`
with `details.review="pending"` (the review queue below). Personal digests and
memories stay `local_only`: no personal content is written to a team row or sent
to a cloud route. Digests are redacted, bounded, never a transcript archive, and
undistilled digests expire after `retention_days` (default 14).

## MCP tools

Source of truth: the declarative tool registry `crates/ibis-server/src/registry.rs`.

| Group | Tools |
|-------|-------|
| Capture / session | `capture_observation`, `capture_session_delta`, `load_session_context`, `store_rule`, `get_rules`, `set_working_state`, `get_working_state` |
| CRUD / search | `memory_add`, `memory_search`, `memory_list`, `memory_review`, `memory_promote`, `memory_workstream_list`, `memory_expand`, `memory_update`, `memory_delete`, `memory_history` |
| Forensics | `recent_failures`, `why_changed` |
| Lifecycle | `memory_consolidate`, `memory_share`, `memory_export`, `memory_import` |
| Design / insights | `ingest_design_note`, `memory_insights` |
| Legacy | `provide_collaborative_memory`, `save_reasoning_outcome` |

The memory surface is consolidated (WQ-12 T2.4): `memory_workstream_list` is
the canonical workstream browse tool, and `memory_workstreams` stays registered
as a **deprecated alias** (same handler) for older clients. Likewise,
`provide_collaborative_memory` is deprecated in favor of `memory_add(kind=fact)`
and stays callable. Deprecated tools advertise a `DEPRECATED (use …)` prefix in
their description; no tool was removed or renamed in a breaking way.

Client paste guides: [CLAUDE_INTEGRATION.md](CLAUDE_INTEGRATION.md), [plugin/README.md](../plugin/README.md).

## Review and promotion (WQ-12 T1.3)

A memory whose evidence/confidence did not meet the D1 bar is stored
`status=current` with `details.review="pending"`. Pending rows are **not**
durable truth:

- the default read paths (`load_session_context`, `memory_search`,
  `memory_list`, `get_rules`, `recent_failures`, `ask_project`) hide them;
- `memory_search` / `memory_list` / `recent_failures` accept
  `review=default|pending|accepted|all`; `review=pending` is the review queue
  and `review=all` is the explicit unfiltered browse. An explicit
  `details.review` filter wins over the knob;
- `memory_review(action=list)` lists the queue;
  `memory_review(action=accept|archive, id=…)` records
  `details.review=accepted|rejected`, `details.reviewed_by`,
  `details.reviewed_at` and an optional `details.review_note`. Review is a
  trusted-local governance action (it bypasses the owner-only content guard,
  never edits content), idempotent on replay; archive is soft (history and
  edges retained);
- `memory_promote(id=…, confidence=…, reason=…, evidence=…)` is the strict
  path: confidence ≥ 0.75 **and** evidence. `fix`/`gotcha` always need
  evidence; `decision`/`rule`/`constraint` may qualify through an explicit
  reason. It never deletes or supersedes;
- the VS Code memory tree has a first-class **pending review** root (fed by
  `memory_review(action=list)`) plus the `pending` badge and the **Accept
  Pending Memory** / **Archive Pending Memory** row actions;

No automatic delete or supersede of team memories without a human
confirmation.

## Session-start recall (WQ-12 T1.4)

The IDE hooks inject a bounded recall block at session start, so the agent sees
the top durable team rules/decisions/fixes before its first turn; the contract
still tells it to call `load_session_context` once for full context. The CLI
owns selection and formatting:

```bash
ibis memory session --project MyApp --format text --limit 5 --max-chars 2400 --visibility team
ibis memory session --format cursor --hook-payload --limit 5 --max-chars 2400 --visibility team
```

- Source: `load_session_context` (current only; `details.review=pending` hidden
  by T1.3; the shared hook renders team rows only).
- Selection: `rule`, `constraint`, `decision`, `fix`, `gotcha` in that order,
  deduped by id; per-item 480 chars; default 5 items / 2400 chars;
  deterministic.
- `--visibility team` is the only safe shared-hook setting. Personal memories
  are local-only and must never enter a team/cloud context; `--visibility all`
  is for an interactive local operator only.
- Fail-open: a missing CLI/daemon, a DB/AI error, a timeout or a malformed
  payload leaves the contract (Copilot) or an empty `additional_context`
  (Cursor), never a broken session start.
- `--format json` (default) keeps the raw `load_session_context` payload;
  `--limit` / `--max-chars` / `--visibility` require `text` or `cursor`.
- Topology: the CLI probes the daemon, then the plugin child's loopback bridge
  (WQ-12 F2), so a plugin-only stdio child returns a non-empty recall block
  without a daemon. `IBIS_MCP_URL`/`IBIS_MCP_TOKEN` remain the explicit
  override; a stale bridge file is skipped.

## Health block at session start (WQ-14 T1.4)

`load_session_context` adds an optional bounded `health` block after the
memory payload (absent when empty):

```text
HEALTH: degraded (2 warnings)
- review_backlog: 63 pending, oldest 21d -> memory_review(action=list)
- stale_index: ibis-assistant 38 commits behind -> ingest_code
```

- Source: the latest persisted `health_snapshot` + open `warn`/`error`
  `health_advice` rows; no probe runs on the session path.
- Bounds: worst status, at most 3 advice rows (rule, truncated message,
  concrete action), hard cap 200 estimated tokens.
- Fail-open: any read error, missing snapshot or `health.enabled=false`
  leaves the block out; the rest of the session payload is unaffected.
- `info` advice is excluded; the report/tool/resource still show it.
- `health.notify.session_start=false` disables the block without touching
  the collector or the other surfaces.
- WQ-14 T1.5: advice rows are produced by the deterministic rule engine with
  hysteresis, cooldown, dedupe and lifecycle (`open` -> `acknowledged` |
  `applied` | `dismissed` | `expired`). `health.advice.mode=off` hides the
  block and the persisted advice on the tool/resources; `advise` never
  advertises an auto-safe action. The session block itself never executes an
  action (T2.1 owns the executor).

## Decay and edge aging (WQ-9 T3.5)

With `memory.dynamics.decay_sweep.enabled=true` in `mode=enforce`, the daemon's
maintenance loop sweeps once a day. It decays the stored `relevance_weight` of
`memory`/`reasoning` rows from the most recent of `last_accessed_at`,
`last_decay_at` and `created_at`, then advances `last_decay_at`, so the pass is
idempotent and never double-applies an older access stamp. Pinned rows stay at
`1.0`; slow rows are floored at `0.60` and never go stale; fast/medium rows
become `stale` only when the structural-adjusted weight falls below the tier
floor. The same pass folds `memory_access` into `access_count`/the newest
`last_accessed_at`, decays residual surprise by `residual_gamma`, and ages
`co_activated`/`derived_from` edges from their own `last_decay_at` anchor (the
glial trace uses `last_coactivated_at`, which `coactivate` already aged).
`shadow`/`off` is a no-op; rollback is `decay_sweep.enabled=false`.

### Access log in shadow (WQ-14 D5)

`memory.dynamics.access_log.enabled=true` writes `memory_access` rows also when
`mode=shadow`, so read observability exists before `enforce`. The fold into
`access_count`/`last_accessed_at` and the `co_activated` edges remain
`enforce`-only, so shadow never changes ranking. `mode=off` (or
`memory.dynamics.enabled=false`) keeps the writer silent. Rollback:
`memory.dynamics.access_log.enabled=false`.

### `auto_safe` and the access log (WQ-14 T2.1)

The T2.1 executor may prune the `memory_access` observability log
(`prune_access_log`: `DELETE` rows past
`memory.dynamics.access_log.retention_days`, default 90, clamp 1..3650). That
is the only memory-adjacent table it writes: it never deletes, supersedes or
archives `memory`/`reasoning` rows, never accepts/archives pending review,
never changes `memory.dynamics.mode`, `access_count` or `last_accessed_at`, and
never touches `co_activated` edges or ranking. The whitelist is
`prune_expired_caches`, `prune_access_log`, `prune_health_samples`,
`requeue_expired_tasks` (expired leases only, never `cancel_requested`) and
`incremental_ingest`; `health.advice.mode=off|advise`, `health.enabled=false`
and `health.advice.dry_run=true` stop or dry-run every action. A successful
prune is audited in `health_advice.outcome` (`applied_by=auto_safe`) and in the
`health_action` log; the content of the access log is never copied into either.
The executor's own SQL only writes `memory_access` among memory-adjacent
tables; `incremental_ingest` delegates to the existing product ingest path
(git + code ingest + the normal post-ingest stale refresh), not to a new memory
mutation.

### Access-log kill switch (WQ-14 T3.1)

The `memory.dynamics.access_log.enabled=false` rollback lever was exercised
live on a scratch 4.0.0 store through the T1.2 activity path
(`record_hit_activity` -> buffer -> flush): the buffer stays empty, the flush
writes 0 accesses and `memory_access` gains no row. The same path with
`enabled=true` writes one row (positive control), so the switch is the writer
gate, not a broken test. Evidence:
[2026-11-30-wq14-t31-evidence.md](planning/2026-11-30-wq14-t31-evidence.md).

## Payload budgets (WQ-9 T4.2)

When `memory.dynamics.mode=enforce`, the read surfaces are bounded by the
`memory.dynamics.payload_budget` knobs: `memory_search` 2000 tokens,
`load_session_context` 4000, `memory_expand` 4000. The cut is whole-item from
the ranked tail (the lowest scores/weights first); at least one hit is always
kept, and the response reports `truncated` + `omitted_count` (or the session
`budget{tokens,truncated,omitted_count}`). `memory_export` stays unbounded.

`load_session_context` now runs one semantic search (the old code ran two
near-identical ones), derives `decisions` from the same ranked list, and adds
`session_id`, `tiers{fast,medium,slow}` and `budget`. The same `session_id`
feeds the access log through the process-local buffer, so repeated sessions
become the `distinct_sessions` evidence the invariance promotion needs.
`memory_search` accepts `tier`, `min_weight`, `include_dynamics` and
`session_id`; `memory_list` accepts `tier`; `memory_add`/`memory_update` accept
`tier`/`pin`/`decay_rate`; `capture_observation` accepts `turn_id`/`anchor_refs`;
`memory_consolidate` accepts `mode`/`cluster_id`; `memory_export`/`memory_import`
accept `include_dynamics` (import preserves tier/pin/decay and recomputes
surprise/momentum through the ingest hook). Off/shadow keeps the pre-T4.2
payload shape and the budgets are no-ops; every new field is additive and
defaulted, so old clients keep decoding.

## Automations (WQ-12 T1.5)

The plugin ships two agent automations over the same MCP tools. They capture
and distill; they are not report-only jobs:

- **`nightly-ingest`** (03:00): `ingest_code`, `analyze_logs`,
  `memory_consolidate`, then a review-queue pass. It auto-applies only
  `memory_promote` for pending rows that pass the evidence/confidence gate and
  `memory_review(action=archive)` for clearly-noise pending rows. The report
  lists new `decision`/`fix`/`rule`/`constraint`/`gotcha` rows, pending rows,
  merged duplicates, archived noise, and ticketing health.
- **`weekly-consolidate`** (Friday 10:30): searches memory per kind, lists
  duplicates/near-duplicates, runs `memory_consolidate`, auto-applies only
  same-kind merges at the effective safe bar (`ai.consolidation.safe_merge_similarity`,
  default 0.90; the tool reports the value it used) and noise archive, and
  reports kept/updated/deleted per kind plus the highest-impact missing memory.
  The continuous daemon loop keeps `ai.consolidation.dup_similarity_min`
  (default 0.80); the explicit tool is the stricter path and accepts an
  optional `similarity_min` override for a deliberate deep merge.

Both present a table and wait for human confirmation before superseding or
deleting a team typed memory and before accepting a pending row below the
evidence/confidence bar. Neither hard-deletes a team memory; archive is soft.
Personal content stays local-only and never enters a team row or the report.
The daemon loop is continuous; the automations are the explicit curated trigger
and the nightly report. When a daemon already owns a consolidation pass, the
tool says so and the automation does not start a second one. Sources:
[../plugin/automations/nightly-ingest.automation.md](../plugin/automations/nightly-ingest.automation.md),
[../plugin/automations/weekly-consolidate.automation.md](../plugin/automations/weekly-consolidate.automation.md).

## CLI

Same binary talks to a running server (`POST /mcp`):

```bash
ibis memory add --project MyApp --text "Prefer Streamable HTTP" --kind decision --title "MCP transport"
ibis memory search "auth timeout" --project MyApp --kind fix
ibis memory session --project MyApp
ibis memory session --project MyApp --format text --limit 5 --max-chars 2400 --visibility team
ibis memory review list --project MyApp
ibis memory review accept <id> --note "checked against the ADR" --evidence docs/adr/0001.md
ibis memory review archive <id> --note "routine output"
ibis memory promote <id> --confidence 0.8 --reason "owner stated the decision"
ibis memory promote <id> --evidence test:auth_flow
ibis memory capture --project MyApp --text "Flaky test needs sleep on Windows"
ibis memory state set --project MyApp --content "Migrating memory layer"
ibis memory state get --project MyApp
ibis memory rule --project MyApp --title "No force-push main" --content "..."
ibis memory rules --project MyApp
ibis memory share <id> --visibility team
ibis memory expand <id>
ibis memory history <id>
ibis memory bootstrap-git-store [--dry-run]   # render durable claims into .ibis/claims/ (one commit)
ibis memory rebuild-git-notes [--dry-run]     # rebuild refs/notes/ibis-claims pointers from the claim index
ibis memory project --target agents-md|claude-md [--project P] [--path F] [--branch B] [--check] [--dry-run]
ibis optimize   # RAFT; consolidation also via MCP memory_consolidate
```

`memory add` without typed flags still maps to `provide_collaborative_memory`. Any typed flag (`--kind`, `--title`, `--visibility`, …) routes to `memory_add`.

## One-way doc projection (G19)

`ibis memory project` renders current team `rule`/`constraint`/`gotcha` rows into an owned marker region of `AGENTS.md` or `CLAUDE.md`:

```markdown
<!-- ibis:begin memory -->
<!-- ibis:project: MyApp -->
## Ibis memory
...
<!-- ibis:end memory -->
```

- Only the region between the markers is owned and rewritten; every byte outside it is untouched. The one append exception: a missing final newline is added and one blank separator line is inserted before the block.
- One block per file. A different project name, unbalanced markers or duplicate blocks are refused without writing. The parser is line-based: a marker inside a fenced code block is still a marker (ambiguity is refused).
- Deterministic: `kind` → confidence desc → title → id, 20 per kind / 60 total, no timestamps or hashes. Rendering neutralizes marker injection and collapses content to one line.
- Atomic write (`<file>.ibis-tmp.<pid>` + rename; the scratch file is cleaned up on failure, and a read-only destination fails with an actionable error), file EOL preserved; a new file uses LF.
- `--check`: exit 0 = up to date, 1 = missing/stale, 2 = parse/usage. `--dry-run` prints the block and writes nothing.
- **No read-back**: `memory_import` accepts JSON only; these files are never imported. The "not a markdown sync bus" statement in the README holds.
- Only `status=current`, `visibility=team` rows reach the file (personal and derived observations are excluded server-side); `--branch` includes empty-branch rows plus the named branch.

## Git claim store and degraded reads

Durable claims (`decision` / `rule` / `fix`) can live as files under `.ibis/claims/` in the project repo (durable, PR-reviewable); SurrealDB stays a derived index. `memory bootstrap-git-store` renders existing claims into one commit; later claims are committed automatically when added with a git context. Personal claims follow the `memory.git_store.personal_claims` policy (`db_only` default on server, `stub` default in personal mode, `in_repo` optional).

Reading history stays honest about what git alone can answer:

- `as_of_project`, `ask_project` (`at_ref`), `knowledge_diff` work **without SurrealDB** (fresh clone, plugin child, DB down): claims are parsed from `.ibis/claims/` at the queried ref and labeled `source_kind=claim_file`; `stub` files show **title only**. Degraded replies carry `degraded: true` (or `degraded: true` inside the diff payload), and the server logs a `[degraded] … served N claim(s)` line when a degraded read actually serves claims (zero-claim reads stay silent).
- Semantic channels (vector search, agentic ask, `memory_search`) still require SurrealDB — degraded mode never pretends git can answer those.
- **Shallow clones** (CI checkouts, depth-1 fetches) cannot prove ancestry: ancestry-based reads fail closed with a `shallow_history` error — deepen the clone (`git fetch --unshallow`) instead of trusting an empty world slice. This applies to personal mode and plugin children too, not only the server.
- In `ask_project at_ref` replies, tree claim files keep a floor of 3 slots at the shared result cap, so a full ranked board cannot evict them; the floor is a minimum, not a maximum — tree claims beyond it fill capacity ranked hits leave unused (a tree-only store still fills the reply). Ranked hits keep score order and tree claims trail unranked.
- Notes on `refs/notes/ibis-claims` are optional commit↔claim cross-links (`memory rebuild-git-notes`); they are pointers, never knowledge, and are rebuilt from the claim index. Claim commits also annotate themselves best-effort (a post-claim-commit notes hook writes the pointer note right after the commit lands), so notes stay fresh between explicit rebuilds; a failed notes write never fails the claim write.
- `as_of` code reads at resolved refs go through an optional **hot-ref byte cache** (`file_at_commit`, world-state spec §5.3/§6.1 strategy B): keyed by full commit OID + path — both immutable — so a hit is always the exact bytes git would return, while misses fall through to git and populate the cache best-effort. Storage stays bounded (reads older than 30 days are pruned after ingest). Kill-switch: `world_state.code_cache_disabled: true` in config.json leaves every read on the direct git path (strategy A) — correctness never depends on the cache.
- Keep `.ibis/` **not** in `.gitignore`: the claim store commits into that path, and an ignored directory makes the claim commit fail with a clear error.

## Settings UI

At `http://127.0.0.1:<port>/settings/` (or **Ibis: Open Settings**):

- Browse / filter by kind, status, visibility
- Toggle personal ↔ team per row
- Export JSON
- Optional checkbox: write regenerable `.ibis/memory/*.md` (`memory.projection_enabled`, default **off**)

## Config

```json
{
  "memory": {
    "projection_enabled": false
  }
}
```

Tracked default: `config_master.json`. Projection never becomes a sync mechanism — regenerate from SurrealDB only.

## Runtimes and sharing

| Runtime | Where memory lives | Share with another runtime |
|---------|--------------------|----------------------------|
| `personal` | Personal data dir / SurrealDB | Shared by default for that host |
| `plugin` (isolated spawn) | `%LOCALAPPDATA%\ibis\plugin` (or `IBIS_DATA_DIR`) | `memory_export` → `memory_import`, or attach via `IBIS_MCP_URL` |
| `server` | Server SurrealDB | Same instance = shared team memory |

Prefer one personal HTTP daemon + `IBIS_MCP_URL` when Cursor and VS Code both need the same memory table. Details: [runtime_modes.md](runtime_modes.md), [ide_host_and_lm_bridge.md](ide_host_and_lm_bridge.md).

## IDE commands

- Cursor: **Ibis: Remember**, **Ibis: Set working state** (plus `sessionStart` bounded team recall and the `stop` automatic capture hook)
- VS Code: same command titles via the extension plus **Ibis: Capture Session** (workspace git state + optional summary via `capture_session_delta`); VS Code has no stop hook, so capture is explicit or agent-driven (`capture_session_delta` when a transcript path exists, otherwise `capture_observation`)

## Related

- Hybrid retrieval / AI: [ai_and_settings.md](ai_and_settings.md)
- Auto-capture / continual learning (WQ-12): `memory.capture.*` contract (T0.1), the deterministic capture surface (T0.2: `capture_session_delta`, `ibis memory capture --transcript`), native harness readers + one-line hooks (T0.3), multi-candidate extraction (T1.2), the review/promotion gate (T1.3: `memory_review`, `memory_promote`, `review=…` filters), bounded session-start recall (T1.4: `ibis memory session --format text|cursor`), the automations (T1.5) and the eval gate (T2.1, default `hybrid`). Plan: [2026-11-20-wq12-memory-autocapture-spec.md](planning/2026-11-20-wq12-memory-autocapture-spec.md)
- IDE capture, recall and automation surfaces: [ide-integrations.md](ide-integrations.md)
- Historical context: [2026-10-09-memory-absorption-design.md](superpowers/specs/2026-10-09-memory-absorption-design.md)
- Changelog: [../CHANGELOG.md](../CHANGELOG.md)
