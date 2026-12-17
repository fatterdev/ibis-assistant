# Hybrid AI and Settings UX

**Date:** 2026-11-12 (WQ-8 update)
**Status:** Implemented
**Design:** [superpowers/specs/2026-09-19-hybrid-reasoning-settings-design.md](superpowers/specs/2026-09-19-hybrid-reasoning-settings-design.md)
**Plan:** [superpowers/plans/2026-09-19-hybrid-reasoning-settings.md](superpowers/plans/2026-09-19-hybrid-reasoning-settings.md)
**WQ-8 plan of record:** [planning/2026-11-12-wq8-llm-endpoints-spec.md](planning/2026-11-12-wq8-llm-endpoints-spec.md)

Operator guide for embeddings, hybrid reasoning, the endpoint registry, agent
backends, multi-cloud keys, hardware auto-tier, the CLI wizard and the Settings
UI/onboarding.

## Defaults

| Area | Default |
|------|---------|
| Endpoints | `ai.endpoints` named registry (HTTP + agent kinds); wizard/Settings write it, legacy `clouds.*` migrates in memory |
| Agent backends | `ai.agent_backends`, six built-ins; disabled until explicitly enabled |
| Embeddings | `ai.embedding.endpoint|model|dimensions` (default 768); empty endpoint = legacy `provider` path (Ollama by default) |
| Embeddings (legacy) | Ollama `nomic-embed-text` (dedicated; never reuse chat models for vectors) |
| Reasoning | `provider=hybrid`, `model=auto` |
| Local auto-tier | S→`granite4.1:3b`, M→`qwen2.5-coder:7b`, L→`gemma4:12b`, XL→`muse-glimmer` |
| Per-task routing | D10: each call site pins `local:S/M/L/XL` from `model_overrides`; an explicit `model` or `always_smallest_local=true` keeps one local model |
| Cloud | Multi-cloud pool: Gemini, OpenAI-compatible, Claude; `routing.cloud_provider=auto` |
| CPU-only PCs | `use_cloud_when_no_gpu=true` — quality routes prefer cloud when keys exist |
| Plugin fallback | Context-only pack when local and cloud fail (`context_only_fallback`) |

AMD and NVIDIA are both supported for tier detection (Ollama ROCm/CUDA/Vulkan report + WMI). If a discrete GPU is present but Ollama runs on CPU, tier S is used and a diagnostic is logged.

### Local embedding pipeline (Ollama)

`POST /api/embed` calls carry three guards (`crates/ibis-ai/src/ollama.rs`); the
memory tree browses kinds with the embedding-free `memory_list` tool, so
semantic embeds fire only for real queries:

| Guard | Behavior |
|-------|----------|
| `keep_alive` | `"30m"` per call keeps `nomic-embed-text` resident (Ollama default `5m`; a cold reload costs ~4s). The API parameter overrides the server `OLLAMA_KEEP_ALIVE` for the embedding model — `IBIS_OLLAMA_KEEP_ALIVE` changes it. |
| Query cache | Identical input texts reuse the in-process embedding (cap 1024 entries, cleared wholesale when exceeded). |
| FIFO queue | One in-flight `/api/embed` per permit, default `1` (matches `OLLAMA_NUM_PARALLEL=1` and the Windows+Radeon single-model limit); `IBIS_OLLAMA_EMBED_CONCURRENCY` raises it when the local server allows more. Cache hits never queue. |

Ollama exposes no API for its concurrency settings (`/api/ps` and `/api/show`
carry no parallelism field), so the queue defaults to the safe value and is
overridable by hand.

### Persistent embedding cache (B6, opt-in)

The in-process map is L1; an **L2 disk cache on SurrealDB** survives process
restarts and re-indexes. Opt-in via `ai.embedding.disk_cache: true` (default
`false` — no behavior change on stock installs):

| Knob | Default | Behavior |
|------|---------|----------|
| `ai.embedding.disk_cache` | `false` | `OllamaProvider` consults the `embedding_cache` table (exact-key lookup, no ANN) **before** the HTTP batch and writes fresh vectors back after the response. The FIFO queue still gates only HTTP calls — an L2 hit never queues. |
| `ai.embedding.disk_cache_ttl_secs` | `2592000` (30d) | Boot-time prune of `embedding_cache` rows older than the TTL (`created_at`), same pattern as the `file_at_commit` prune. |

Cache key: `{model}:{dim}:{sha256(text)}` — model and dimension are inside the
key, so a model/dimension switch can never read stale vectors. The dimension
must match the schema's DiskANN `DIMENSION` (768); a row with a mismatched
length is treated as a miss. Store failures degrade transparently to the HTTP
path (the seam is best-effort, like `CostStore`). The L1 wholesale clear stays
as-is: the DB is strictly L2.

### Exact-match response cache (D12, opt-in)

The **exact-match tier** of the D12 response cache ships first; the semantic
tier is deliberately excluded (a wrong semantic hit is a silent quality
regression — it needs calibration data and an error metric first). Opt-in via
`ai.response_cache.enabled: true` (default `false`):

| Knob | Default | Behavior |
|------|---------|----------|
| `ai.response_cache.enabled` | `false` | Wraps the assembled reasoning stack in `ibis_ai::CachedGenerate`. Only calls that carry a `ResponseCacheSpec` consult the cache; everything else (including `ask_project`/agentic) is a transparent pass-through. |
| `ai.response_cache.ttl_secs` | `604800` (7d) | Boot-time prune of `llm_response_cache` rows older than the TTL (`created_at`). |

Only three deterministic call sites opt in:

| Call site | Invalidation context |
|-----------|----------------------|
| Semantic log analysis (`log_analyze`) | Resolved code-index HEAD (`head:<oid>`) |
| Ingest rule synthesis (`rule_synth`) | SHA-256 fingerprint of the `rules/*.yml` directory |
| ast-grep rule generation (`ast_rule_gen`) | SHA-256 fingerprint of the `rules/*.yml` directory |

Cache key: `{call_site}:{model}:{sha256(context, full_prompt)}` — the model
component is `AIProvider::cache_identity`, which composite providers override
with their routing fingerprint (tier models + cloud order), so a model switch
can never read a response cached under a different configuration. A hit
returns the stored text with no usage metadata (zero billed tokens). The store
is best-effort, like B6: a missing DB, a lookup failure or a disabled flag
degrades to the live provider; provider errors are never cached.

Runtime note: the decorator is installed when the AI stack is assembled. In
plugin mode a workspace bound *after* startup keeps the cache off until the
next start (the AI stack is not rebuilt on late binding), exactly like the B6
embedding cache.

## Prompt stability (D13)

Every cloud AI call site follows one written convention, enforced by
construction (the instructions block is a byte-stable `const` snapshot-tested
in its own crate):

> **byte-stable instructions block per call-site → variable context → query
> last**; no timestamp or request-id may enter the prefix.

| Call site | Crate | Stable prefix const |
|-----------|-------|---------------------|
| Semantic log analysis (`build_analyze_prompt`) | `ibis-ingest-logs` | `ANALYZE_INSTRUCTIONS` |
| Log-format discovery (`discover_format`) | `ibis-ingest-logs` | `DISCOVER_FORMAT_INSTRUCTIONS` |
| ast-grep rule generation (`build_ast_rule_prompt`) | `ibis-ingest-logs` | `AST_RULE_INSTRUCTIONS` |
| Ingest rule synthesis (`build_ingest_synth_prompt`) | `ibis-ingest-code` | `INGEST_SYNTH_INSTRUCTIONS` |
| Observation distillation (`build_distill_prompt`) | `ibis-optimization` | `DISTILL_INSTRUCTIONS` |

The extension fingerprint of rule synthesis and the proposed language of the
ast-rule prompt are variable content: they live **after** the stable prefix.

### Prompt-cache billing

`UsageMetadata` carries `cached_content_token_count` (provider-mapped: Gemini
`cachedContentTokenCount`, OpenAI-compat `prompt_tokens_details.cached_tokens`,
Claude `cache_read_input_tokens`). `CostTracker.record_usage` scales the billed
prompt side by the approximation `prompt − 0.9 × cached` (cache reads bill at
~10% of full prompt price), so `tokens_used` accumulates **billed** tokens and
the debug log reports the saving. The rate is the blended $0.15/1M when the
provider exposes no pricing hint; an endpoint with `cost`/`usd_per_mtok_*`
bills its own rate (`free`/`subscription` = $0 API cost). Anthropic
`cache_control` is not sent in v1 — v1 relies on provider-automatic caching +
prefix stability.

## Per-task local model routing (D10)

Each LLM call site declares the local complexity tier it needs; the hybrid
router picks the matching `model_overrides` model instead of giving every task
the single auto-tier model. Hints are case-insensitive and keep the existing
cloud contract:

| Hint | First step | Fallback |
|------|-----------|----------|
| `local:S` / `local:M` / `local:L` / `local:XL` | local tier model | cloud (CPU-only + `use_cloud_when_no_gpu` prefers cloud first) |
| `local_only:<tier>` | local tier model | none (never cloud) |
| `quality` | cloud | local |
| `auto` / `bulk` / `bulk_local` / `local_only` | unchanged | unchanged |

| Call site | Crate | Hint |
|-----------|-------|------|
| Memory insight labels | `ibis-search` | `local:S` |
| Log root-cause refinement | `ibis-ingest-logs` | `local:S` |
| RAFT synthetic QA | `ibis-optimization` | `local:S` |
| Memory consolidation (team) | `ibis-optimization` | `local:M` |
| Memory consolidation (personal) | `ibis-optimization` | `local_only:M` |
| Bounded-decision shadow (team + personal) | `ibis-optimization` | `local_only:S` |
| Semantic log analysis / format discovery | `ibis-ingest-logs` | `local:M` |
| Ingest rule synthesis | `ibis-ingest-code` | `local:M` |
| ast-grep rule generation | `ibis-ingest-logs` | `local:M` |
| Agentic ReAct ask | `ibis-search` | `local:L` |

The tier map is built at startup from `ai.reasoning.model_overrides`; a tier
whose model equals the default local model is omitted (the router falls back to
the default provider), and an explicit `ai.reasoning.model` or
`always_smallest_local=true` pins the local lane to one model (no tier map).
Providers are cheap handles: Ollama pulls a tier model only when a call site
first uses it. One provider is pinned for the whole ReAct loop, so the model
never switches mid-task (affinity). Routing is logged at debug level
(`ibis_ai::router`, `hint`/`tier`/`local_model`) and the assembled map at
startup.

## Bounded decisions (D11)

Closed, repeated decisions ("is this observation noise?") use a typed
single-turn primitive instead of free-form JSON generation:
`decide(state, questions)` returns a probability distribution per question
plus the confidence margin (`max - second`). The caller owns the abstention
policy — auto above θ_auto, the current generative path in between, and a
conservative default below θ_escalate. The primitive never decides on its own.

`ai.decide.shadow` (default `true`) turns on shadow mode: the memory
consolidation computes the `is_noise` decision next to the generative verdict
and logs a `decide_shadow` record (`observation`, `rubric`, `decision_llm`,
`best`, `probs`, `confidence`, `agreement`) without changing behavior. The
shadow measurement routes `local_only:S` for team and personal observations
alike: it must calibrate the tier-S model, never a cloud fallback (a missing
tier-S model skips the pass with one warning). The deterministic C9 pre-match
stays zero-AI and is not shadowed.

The rubric is versioned (`is_noise.v1`) and pinned by the calibration dataset:

```bash
# Tier-S local model (Ollama)
ibis eval decisions --dataset evaluations/decisions/cases.yaml \
  --provider ollama --model granite4.1:3b --min-agreement 0.80

# Any OpenAI-compatible local server
ibis eval decisions --dataset evaluations/decisions/cases.yaml \
  --provider openai_compat --url http://127.0.0.1:8080/v1 \
  --model qwen3.8-27b --api-key local --min-agreement 0.80
```

The JSON report carries agreement, mean confidence and the
auto/escalate/default buckets at `--auto-threshold` (default 0.75) and
`--escalate-threshold` (default 0.40). The run is manual/owner (a live chat
model is required); `cargo test` validates the committed dataset and the
report math without a model. The 08/11 baseline
(`baseline-2026-11-08-qwen3.8-27b.json`) is 40/40 with agreement 0.975 on a
local `qwen3.8-27b` (the tier-S `granite4.1:3b` was not installed on the
measuring host); the single miss is in the default bucket (confidence 0.20)
and a prior run scored 1.000, so the residual is sampling variance at temp
0.001. The tier-S run remains the activation gate. Activation (routing the
consolidation decision through `decide()`) is a later phase driven by the
shadow agreement numbers.

## Derived observations (C8, on by default)

The observation engine distills the structural graph (shared `root_cause`,
shared issue, shared symbol, shared file) into derived `kind=observation`
rows: `store=derived`, deterministic ids (`obs_<signature_hash>`), read-only
against every mutation surface (edit the source memories and let the next
pass regenerate). On by default since WQ-12 T0.1 (`ai.observations.enabled:
true`); set `false` to leave every existing row inert.

| Knob | Default | Behavior |
|------|---------|----------|
| `ai.observations.enabled` | `true` | Master switch for the ingest hook and the synthesis pass. |
| `ai.observations.min_cluster_size` / `max_members` | `2` / `12` | Components below the minimum are dropped; above the cap they are dropped whole, never truncated. |
| `ai.observations.hub_degree_max` | `10` | Signatures touching more memories are excluded (a hub cannot swallow the repo). |
| `ai.observations.max_clusters_per_repo` | `25` | Per-repo cluster cap per reconcile pass. |
| `ai.observations.max_members_examined` | `500` | Eligible-memory bound of the extraction. |
| `ai.observations.max_scopes_per_project` | `8` | Scope cap per project pass: `team` plus up to 7 personal owners. |
| `ai.observations.max_llm_summaries_per_pass` | `10` | LLM synthesis cap (the only token-spending stage; bucket `system:memory_observations`). |
| `ai.observations.families` | all four | Whitelist of `fix_root_cause` \| `issue` \| `symbol` \| `file`; unknown names are dropped with a warning, an all-unknown list falls back to all families. |
| `ai.observations.decide_shadow` | `false` | D11 shadow measurement of the deterministic accept filters (`observation_accept.v1`, log-only, `local_only:S`). |

Two phases, one algorithm: the **ingest hook** runs a deterministic
`InvalidateOnly` reconcile after the staleness/anchors passes (seven bounded
queries + union-find; zero LLM, zero embedding, zero creates — it marks
changed rows `stale` and archives vanished ones), and the **consolidation
pass** (`memory_consolidate`, tool and daemon alike) runs `Full`: reconcile +
one LLM summary per backlog row (`local:M`; personal `local_only:M`;
temperature 0.001, 512 tokens, one retry on invalid JSON/foreign ids) with a
deterministic fallback when the provider is absent or fails, then the content
embedding. Evidence is hashed: an unchanged row is a no-op (zero LLM), an
embedding-less `llm` row retries the vector only.

Reading surface: derived rows appear in `memory_list` (`store=derived`),
`memory_search` (semantic), the `ask_project` memory channel and
`memory_expand` (members via `derived_from`). They are excluded from
`memory_export` and the `.ibis/memory` projection (a derived row without its
graph is meaningless and would re-import writable). Hard delete stays
available to a trusted local actor as maintenance.

Deterministic gate (no LLM, live engine):

```bash
ibis eval observations --dataset evaluations/observations/dataset.yaml \
  --url ws://127.0.0.1:38000
```

Eight golden cases pin exact memberships, scope isolation, hub defense,
split/merge supersession and the `signature_hash` values (a hash-domain
change requires regenerating the pins).
## Agentic ask loop (E14)

`ask_project`'s ReAct lane (SEARCH / FINAL ANSWER over the hybrid ask) is
bounded by `search.agentic.*`. The block is optional — a config without it
loads the defaults; raw values are clamped with a warning at service build,
never failing the boot:

| Knob | Default | Behavior |
|------|---------|----------|
| `search.agentic.max_steps` | `5` | Hard cap on model calls per ask (clamped `[1, 10]`). |
| `search.agentic.token_budget` | `120000` | Raw-token budget per ask (`0` = brake off; positive values clamped `[4000, 500000]`). Checked **before** every call with a 2000-token output reservation; the loop stops with `budget_exhausted=true`, keeps the evidence gathered so far and answers with an explicit budget message (or the best pending answer during a repair). Budget counts raw tokens (prompt + candidates); the D13 cache discount applies to billing only. |
| `search.agentic.max_repeated_searches` | `2` | Max consecutive executions of the same normalized query (clamped `[1, 5]`). After N executions the next repetition gets an actionable nudge (search not executed); a following repetition stops the loop with `stop_reason=no_progress`. A/B/A resets the counter. |
| `search.agentic.completion_check` | `warn` | `off` \| `warn` \| `enforce`. `warn` logs coverage and accepts; `enforce` demands citation coverage ≥ threshold and asks the same model for **one** repair turn (never a verifier LLM). |
| `search.agentic.completion_min_coverage` | `0.60` | Coverage threshold (clamped `[0, 1]`, compared in base 1000). |

The flag payload is additive on `AgenticResult`: `budget_exhausted`,
`completion_checked`, `repair_turns`, `invalid_citations`,
`search_unavailable`, `stop_reason` (`final_answer`, `max_steps`,
`budget_exhausted`, `no_progress`, `completion_low_coverage`, `ai_error`,
`context_only`, `empty_query`). An empty query short-circuits **before** any
AI/DB call (`stop_reason=empty_query`); a mid-loop AI error after ≥1 step is
best-effort (`ai_error`/`context_only` with the evidence gathered), and with
zero completed steps it propagates as before. A disconnected database sets
`search_unavailable=true` and skips further search attempts (the model is
told to answer from the evidence it has).

`trust`/`citations` (E15) are the deterministic grounding signal in the same
payload: `citations` is the citable catalog (`S1`..`S20`, first-observation
order, deduped), `trust.coverage` is the share of answer claims carrying at
least one valid citation id, and `trust.level`/`score` blend coverage with
source ratio, top score, freshness, kind diversity and citation count (base
1000, no LLM). Trust measures citation presence, not entailment: treat it as
a signal, not a guarantee. `ask_project`/agentic calls are never response-
cached (D12) and always route `local:L` (D10), repair included.

## Memory auto-capture (WQ-12)

WQ-12 turns the typed-memory layer into a continual-learning loop: a harness
hook hands the session transcript to `ibis memory capture`, the CLI writes a
bounded/redacted `session_delta` observation, and the consolidation loop
extracts `decision`/`fix`/`rule`/`constraint`/`gotcha` with evidence. T0.1
ships the **contract and the operational defaults**; T0.2 ships the
deterministic capture surface (core `capture_session_delta`, the CLI
transcript mode and the dedicated MCP tool). **T2.1 flipped the default to
`hybrid`** after the `ibis eval memory-capture` gate passed on both the replay
dataset and the live extractor (precision/noise/secret/token green).

Capture surface (T0.2/T0.3):

```bash
# Canonical or native transcript; the hook is one line and has no logic.
ibis memory capture --transcript "$TRANSCRIPT" --harness cursor \
  --session-id "$SESSION_ID" --project "$PROJECT"

# Harness hook entry point: reads the payload from stdin, maps
# transcript_path/session_id/status, and fails open with `{}`.
ibis hook cursor        # Cursor stop
ibis hook copilot       # Copilot agentStop
ibis hook claude-code   # Claude Code Stop
ibis hook opencode      # OpenCode plugin payload

# Prebuilt digest (no transcript reader) or stdin (`-`).
ibis memory capture --digest "SESSION: …" --harness synthetic --session-id s1
```

Native readers: Cursor JSONL, Copilot CLI `events.jsonl`, Claude Code
`transcript.jsonl` (sidechains skipped), OpenCode `export` JSON. A malformed
or unknown transcript falls back to a bounded raw tail (`fallback=true`)
instead of losing the capture.

### Repo state (T1.1)

At session stop the CLI also reads the repo: `git status --porcelain`,
`git diff --stat`, and the commits created since the first capture of the
session. The base `HEAD` OID is persisted per `(repo, session)` under the
user cache directory (`%LOCALAPPDATA%\ibis-capture` on Windows); when no base
exists the transcript mtime is the fallback. The snapshot is bounded (30
files, 10 commits, 800 diffstat chars, 4 000 serialized JSON chars),
time-limited (4 s total, 1.5 s per git command) and fail-open: a non-git
workspace or a git error yields a `transcript_only` snapshot with a
reduced-coverage note instead of failing the capture.

The snapshot is injected into the transcript as a canonical
`{"type":"repo"}` record (or an `ibis_repo_state` key for the OpenCode export)
and stored additively as `details.repo_state` on the same `session_delta`
observation — **no new table**. Changed paths/commits become canonical events
(`dependency_change` for `Cargo.toml`, `config_change` for workflows/config,
`schema_migration` for migrations, `file_create`/`file_delete`, `commit`, …).
`details.capture_priority` is `fast` or `queued`: in `hybrid`/`full` an
unknown tool is still captured (queued, never skipped), while `signals` mode
uses the fast path as a gate. `details.capture_signals` records the observed
canonical signals and `details.unknown_tool_events` keeps unrecognized tool
names instead of dropping them.

`ibis memory capture --transcript … --repo <path>` overrides the repo root;
`--no-repo-state` (or `IBIS_CAPTURE_REPO_STATE=off`) skips the snapshot and
keeps transcript-only signals.

The MCP tool is `capture_session_delta` (dedicated: deterministic digest,
`capture_hash` idempotency, redaction and `details.capture=session_delta`).
Replay of the same `(project, session, turn, digest)` returns
`status=duplicate` and creates no second row; `mode=off` returns
`status=disabled` without touching the database. `capture_observation` stays
the raw-finding surface and is not overloaded with session semantics.

Extraction (T1.2): the consolidation loop branches on
`details.capture=session_delta` and calls `extract_session_delta` — one bounded
digest produces zero or more `decision`/`fix`/`rule`/`constraint`/`gotcha`
memories with evidence. `merge`/`supersede` targets must be in the candidate
window; an explicit user statement (`explicit_intent`) can promote
decision/rule/constraint to `current`, everything else stays
`details.review=pending`. The digest is archived after a successful pass and
retried on failure.

Review and promotion (T1.3): pending rows are hidden from the default read
paths (`load_session_context`, `memory_search`, `memory_list`, `get_rules`,
`recent_failures`, `ask_project`). `memory_search`/`memory_list`/
`recent_failures` take `review=default|pending|accepted|all`; `review=pending`
is the queue. `memory_review(action=list|accept|archive)` drives the human
queue (trusted local actor, idempotent, soft archive, records
`details.reviewed_by`/`reviewed_at`/`review_note`); `memory_promote` is the
strict path (confidence ≥ 0.75 plus evidence; fix/gotcha always need evidence,
decision/rule/constraint may use an explicit reason). Neither tool auto-deletes
or auto-supersedes team memories.

Eval (T2.1; repeat/aggregation F1):

```bash
# CI-safe replay (committed responses) — the deterministic gate.
ibis eval memory-capture --dataset evaluations/memory_capture/cases.yaml --provider replay

# Live quality gate: 3 runs in one invocation, gated on the aggregate.
ibis eval memory-capture --dataset evaluations/memory_capture/cases.yaml \
  --provider openai_compat --url https://api.deepinfra.com/v1/openai \
  --model deepseek-ai/DeepSeek-V4.1-Flash-1017 --api-key "$OPENAI_API_KEY" \
  --repeat 3
```

The gate is precision ≥ 0.85 for rule/constraint, ≥ 0.80 for decision/fix,
noise ≤ 0.15, zero secret leakage and the digest within `max_delta_chars`;
per-case `noise_max`/`proposed_max` are enforced too.

`--repeat N` (default `1`, range `1–10`) runs the whole dataset N times and
emits one report. The historical single-run keys stay unchanged (`pass`,
`precision`, `recall`, `noise_rate`, `secret_leakage`, `max_digest_chars`,
`max_prompt_chars`, `token_budget_ok`, `gates`, `cases`); the report adds
`repeat`, `runs[]` (per-run metrics + gates) and `aggregate` (strategy and hard
invariants). `ibis eval memory-capture --help` prints the same contract.

Aggregation rule:

- **Median** for the stochastic quality metrics: per-kind precision/recall,
  `noise_rate` and the per-case `noise_max`/`proposed_max` bounds. `N = 1` is
  the identity, so the measured single-run values are unchanged. Integer counts
  use the lower median; floats use the statistical median (even `N` averages
  the two middle values).
- **Every run** for the hard invariants: any secret leakage, any per-case
  extraction/parse error and any token-budget overrun fails the aggregate.
  These are never averaged away; the gate strings name the offending run
  (`run 2: …`).
- `cases` carries the per-case medians for inspection; the `memories` list is
  the diagnostic payload of the run closest to those medians.

Replay is deterministic: for the same dataset, `--repeat N` produces identical
per-run values (no timestamps, random ids or run-order values in the JSON). The
replay gate is the CI gate. The live extractor runs at `temperature: 0.1`, so a
single live red is expected occasionally: run `--repeat 3` and read the
aggregate. `N = 3` is the minimum that gives the tolerance property (with
`N = 2` the median averages the two runs, so one red still pulls the metric
down); never lower a threshold to make a run green; a repeated red is the
regression signal.

The block is optional and never fails the boot: caps are clamped with a
warning by `CapturePolicy`, an unknown `mode` falls back to `off`, and
unknown fast-path signals are dropped.

```json
"memory": {
  "capture": {
    "mode": "hybrid",
    "max_delta_chars": 16000,
    "max_turns": 12,
    "retention_days": 14,
    "redact": true,
    "policy_version": "capture_policy.v1",
    "fast_path": {
      "min_files_changed": 1,
      "min_tool_calls": 2,
      "require_completed": true,
      "signals": ["file_edit", "test_run", "build", "commit", "pr",
                  "config_change", "dependency_change", "schema_migration",
                  "user_correction", "explicit_intent"]
    },
    "keywords": ["remember", "decision", "rule", "constraint", "never",
                 "always", "from now on", "ricorda", "decisione", "regola",
                 "vincolo", "mai", "sempre", "da ora in poi"]
  }
}
```

| Knob | Default | Behavior |
|------|---------|----------|
| `memory.capture.mode` | `hybrid` | `full` captures every stop and extracts immediately; `hybrid` captures every stop and uses the fast path only for priority; `signals` makes the fast path a gate; `off` disables capture. Unknown values warn and resolve to `off`. |
| `memory.capture.max_delta_chars` | `16000` | Hard cap on the bounded digest (`[256, 1000000]`). |
| `memory.capture.max_turns` | `12` | Transcript turns kept in one digest (`[1, 200]`). |
| `memory.capture.retention_days` | `14` | Retention of non-distilled `session_delta` observations (`[1, 3650]`). |
| `memory.capture.redact` | `true` | Run the deterministic redactor (provider tokens, auth headers, key/value assignments, URL credentials, PEM keys) before the digest is stored or sent to a model. |
| `memory.capture.policy_version` | `capture_policy.v1` | Versioned policy id; bump it when the keyword/signal semantics change. |
| `memory.capture.fast_path.min_files_changed` / `min_tool_calls` | `1` / `2` | OR arms of the fast path (`0` disables an arm). |
| `memory.capture.fast_path.require_completed` | `true` | An aborted turn is still captured in `hybrid`, but only in the slow queue. |
| `memory.capture.fast_path.signals` | ten canonical signals | Whitelist: `file_edit`, `test_run`, `build`, `commit`, `pr`, `config_change`, `dependency_change`, `schema_migration`, `user_correction`, `explicit_intent`. |
| `memory.capture.keywords` | EN/IT list | Fast-path hints only; in `full`/`hybrid` they never suppress a digest. |

The operational defaults flipped by the same task are:

| Knob | Default | Behavior |
|------|---------|----------|
| `ai.consolidation.enabled` | `true` | The daemon-owned consolidation loop runs in `ibis run` / `ibis serve --team`; `--consolidate` still forces it on, `false` opts out. stdio/plugin children never run it. |
| `ai.consolidation.dup_similarity_min` | `0.80` | Duplicate floor for the continuous daemon loop. Clamped to `[0, 1]`. |
| `ai.consolidation.safe_merge_similarity` | `0.90` | Duplicate floor for the explicit `memory_consolidate` tool (weekly/nightly automations). The tool reports the effective value; an optional `similarity_min` argument overrides it for one pass. The daemon loop is unaffected. |
| `ai.observations.enabled` | `true` | C8 derived observations (ingest hook + consolidation-pass synthesis). |
| `memory.dynamics.enabled` / `mode` | `true` / `shadow` | WQ-9 shadow rollout; every subsystem stays off, so ranking is unchanged. `enforce` still waits for WQ-9 T3.1/T3.2/T4.1/T5.1/T5.2 + the p95 fix. |

Rollback: `memory.capture.mode=off`, `ai.consolidation.enabled=false`,
`ai.observations.enabled=false`, `memory.dynamics.enabled=false`.

## Memory dynamics (WQ-9)

`memory.dynamics.*` configures the surprise-gated memory dynamics (multi-slot
fast weights, directional momentum, glial synapses, decay, promotion by
invariance and the nested fast/medium/slow loops). The block is optional — a
config without it loads the defaults below. Since WQ-12 T0.1 the master flag
is **on** with `mode=shadow`, while every subsystem stays off, so ranking and
storage are byte-for-byte the pre-WQ-9 behavior. Raw values are clamped with a
warning at service build and **never fail the boot**; unknown `mode` values
fall back to `shadow` with a warning. With `enabled=false` every dynamics
method is a no-op (the rollback).

Rollout is per subsystem (`ingest`, `retrieval`, `promotion`, `decay_sweep`):
the master flag alone changes nothing, and each switch can go
`off → shadow → enforce` independently. `shadow` is wired to compute and log
signals under the `dynamics_shadow` tracing target once the call sites land
(debug level: project, anchor kind,
surprise, momentum, threshold, decision) without changing ranking or writing
the database; `enforce` applies them.

> Spec deviation: WQ-9 §2.4.2 sketches the `promotion` key twice (subsystem
> switch and invariance criteria). JSON keys must be unique, so the switch is
> merged into the promotion block as `memory.dynamics.promotion.enabled`.

> Storage (WQ-9 T3.3): the fast-weight slots live in `memory_cluster_slot`
> (one row per slot, ~768 f16 values); the cluster row keeps the bookkeeping
> and `momentum_vec`. In `mode=enforce` the process-local
> `AccessAndSynapseBuffer` batches accesses, co-activations and cluster deltas
> on the `memory.dynamics.buffer` cadence (2 s / 256 entries), so a memory write
> does not pay a per-event cluster rewrite. `shadow` never writes; the buffer
> flushes on graceful shutdown.

| Knob | Default | Behavior |
|------|---------|----------|
| `memory.dynamics.enabled` | `true` | Master feature flag (WQ-12 T0.1). `false` makes every dynamics path a no-op; the subsystems below stay off by default. |
| `memory.dynamics.mode` | `shadow` | `off` \| `shadow` \| `enforce`. Unknown values resolve to `shadow` with a warning. |
| `memory.dynamics.ingest.enabled` | `false` | Ingestion hook (surprise computation, reflection queue). |
| `memory.dynamics.retrieval.enabled` | `false` | Retrieval-time dynamic score (effective weight, momentum, spreading activation). |
| `memory.dynamics.promotion.enabled` | `false` | Tier promotion by invariance. |
| `memory.dynamics.decay_sweep.enabled` | `false` | Daily decay sweep. |

Fast weights (`memory.dynamics.fast_weights`):

| Knob | Default | Range | Behavior |
|------|---------|-------|----------|
| `slots` | `16` | `[1, 256]` | Associative slots K per cluster. |
| `tau_attn` | `0.15` | `[0.01, 10]` | Softmax temperature over slot similarities. |
| `eta_slot` | `0.10` | `[0, 1]` | Delta-Rule step for the attended slots. |
| `mu_slot` | `0.05` | `[0, 1]` | Momentum term of the slot update. |
| `alloc_threshold` | `0.65` | `[0, 1]` | New-slot allocation threshold. |
| `gamma_slot` | `0.90` | `[0, 1]` | Slot-weight EMA decay. |

Surprise (`memory.dynamics.surprise`):

| Knob | Default | Range | Behavior |
|------|---------|-------|----------|
| `semantic_weight` | `0.55` | `[0, 1]` | Weight of `S_sem` in the combined surprise. |
| `structural_weight` | `0.30` | `[0, 1]` | Weight of `S_struct`. |
| `ticket_weight` | `0.15` | `[0, 1]` | Weight of `S_ticket`. |
| `theta_min` | `0.45` | `[0, 1]` | Lower bound of the Welford threshold. |
| `theta_max` | `0.85` | `[0, 1]`, ≥ `theta_min` | Upper bound of the Welford threshold. |
| `theta_k` | `1.5` | `[0, 10]` | Standard-deviation multiplier. |
| `cold_start_threshold` | `0.55` | `[0, 1]` | Threshold before the cluster has enough events. |
| `min_members_for_dynamic_threshold` | `8` | `[2, 1000]` | Events required before the Welford threshold is used. |

Momentum (`memory.dynamics.momentum`):

| Knob | Default | Range | Behavior |
|------|---------|-------|----------|
| `gamma_event` | `0.75` | `[0, 1]` | Base leak factor of the directional integrator. |
| `beta0` | `0.45` | `[0, 10]` | Base surprise gain (`β_mod = β0·(1+0.8·conflict_score)`). |
| `tau_fast_secs` | `21600` | `[1, 315360000]` | Fast timescale (6 h). |
| `tau_medium_secs` | `259200` | `[1, 315360000]` | Medium timescale (3 d). |
| `tau_slow_secs` | `2592000` | `[1, 315360000]` | Slow timescale (30 d). |
| `propagation_depth` | `2` | `[0, 8]` | BFS propagation depth. |
| `propagation_max_nodes` | `20` | `[1, 1000]` | BFS propagation node cap. |
| `propagation_gamma` | `0.5` | `[0, 1]` | Attenuation per propagation hop. |
| `reflection_momentum_threshold` | `0.65` | `[0, 1]` | Momentum arm of the reflection gate. |
| `reflection_hard_threshold` | `0.75` | `[0, 1]`, ≥ previous | Momentum-only reflection escape. |
| `reflection_extreme_threshold` | `0.90` | `[0, 1]`, ≥ previous | Surprise-only reflection escape. |

Top-down, synapse and decay:

| Knob | Default | Range | Behavior |
|------|---------|-------|----------|
| `memory.dynamics.top_down.kappa` | `0.8` | `[0, 1]` | Conflict scaling of `β_mod`. |
| `memory.dynamics.synapse.lambda_base` | `0.02` | `[0, 1]` | Base synaptic decay per day. |
| `memory.dynamics.synapse.lambda_g` | `0.002` | `[0, 1]` | Glial-trace decay per day. |
| `memory.dynamics.synapse.glial_boost_distinct_session` | `0.25` | `[0, 1]` | `δ_g` for a distinct session. |
| `memory.dynamics.synapse.glial_boost_same_session` | `0.05` | `[0, 1]` | `δ_g` for the same/absent session. |
| `memory.dynamics.synapse.w_min` | `0.05` | `[0, 10]` | Synaptic-weight floor. |
| `memory.dynamics.synapse.w_max` | `2.0` | `[0, 10]`, ≥ `w_min` | Synaptic-weight ceiling. |
| `memory.dynamics.decay.default_rate` | `0.02` | `[0, 1]` | Default decay rate per day. |
| `memory.dynamics.decay.access_boost` | `0.15` | `[0, 10]` | `access_boost = 1 + access_boost·ln(1+access_count)`. |
| `memory.dynamics.decay.structural_changed_factor` | `0.25` | `[0, 1]` | Structural factor for `changed`. |
| `memory.dynamics.decay.structural_deleted_factor` | `0.0` | `[0, 1]` | Structural factor for `deleted`. |
| `memory.dynamics.decay.structural_unknown_factor` | `0.75` | `[0, 1]` | Structural factor for `unknown`. |
| `memory.dynamics.decay.min_weight` | `0.15` | `[0, 1]` | Materialization floor. |
| `memory.dynamics.decay.tier_floor.fast` | `0.05` | `[0, 1]` | Fast-tier effective-weight floor. |
| `memory.dynamics.decay.tier_floor.medium` | `0.20` | `[0, 1]`, ≥ fast | Medium-tier floor. |
| `memory.dynamics.decay.tier_floor.slow` | `0.60` | `[0, 1]`, ≥ medium | Slow-tier floor. |

Promotion, buffer, access log, reflection and payload budgets:

| Knob | Default | Range | Behavior |
|------|---------|-------|----------|
| `memory.dynamics.promotion.min_sessions` | `2` | `[1, 1000]` | Distinct sessions required to promote. |
| `memory.dynamics.promotion.min_anchors` | `2` | `[1, 1000]` | Distinct structural anchors required. |
| `memory.dynamics.promotion.min_access_count` | `4` | `[0, 1000000]` | Access count for the anchor-less promotion arm. |
| `memory.dynamics.promotion.min_glial_trace` | `0.50` | `[0, 1]` | Mean afferent glial trace for that arm. |
| `memory.dynamics.promotion.min_confidence` | `0.75` | `[0, 1]` | Minimum memory confidence. |
| `memory.dynamics.promotion.residual_surprise_max` | `0.35` | `[0, 1]` | Maximum residual surprise (stability). |
| `memory.dynamics.promotion.residual_gamma` | `0.8` | `[0, 1]` | Residual-surprise EMA factor. |
| `memory.dynamics.promotion.slow_pass_interval_secs` | `604800` | `[60, 31536000]` | Weekly slow pass. |
| `memory.dynamics.buffer.flush_interval_secs` | `2` | `[1, 3600]` | Access/synapse buffer flush cadence. |
| `memory.dynamics.buffer.flush_entries` | `256` | `[1, 100000]` | Flush entry cap. |
| `memory.dynamics.access_log.enabled` | `true` | — | Write `memory_access` rows; inert while the master flag is off (no writer until T3.3). |
| `memory.dynamics.access_log.top_hits` | `3` | `[0, 1000]` | Top hits captured per search. |
| `memory.dynamics.access_log.retention_days` | `90` | `[1, 3650]` | `memory_access` retention. |
| `memory.dynamics.reflection.cooldown_secs` | `600` | `[0, 86400]` | Per-cluster reflection cooldown. |
| `memory.dynamics.reflection.max_tasks_per_project` | `5` | `[0, 1000]` | Open reflection tasks per project. |
| `memory.dynamics.payload_budget.session_context_max_tokens` | `4000` | `[128, 1000000]` | `load_session_context` token budget. |
| `memory.dynamics.payload_budget.memory_search_max_tokens` | `2000` | `[128, 1000000]` | `memory_search` token budget. |
| `memory.dynamics.payload_budget.memory_expand_max_tokens` | `4000` | `[128, 1000000]` | `memory_expand` token budget. |

### Tier defaults and the weekly promotion pass (WQ-9 T4.1)

Every writer stamps `memory_tier`, `pinned` and `decay_rate` at creation:
observations enter `fast` (decay `0.10`), `rule`/`constraint` and git-owned
claims are `slow` invariants (decay `0.002`, pinned), and every other kind is
`medium` (decay `0.02`). Rules, constraints, critical gotchas and git-owned
claims are pinned; an explicit argument cannot downgrade an invariant. Raw
writers (`store_rule`, the claim-store indexer, working state and derived
observations) use the same defaults.

The daemon-owned maintenance loop (the consolidation worker duty; never a
stdio/plugin client surface) runs `promotion_pass` at most once per
`memory.dynamics.promotion.slow_pass_interval_secs`, tracked in
`system:maintenance.promotion_last_run_at`. The pass scans only
`medium`/`current` rows of the promotion kinds, computes the §2.3.5
`invar_score` from distinct `memory_access` sessions, distinct `derived_from`
anchors, the mean afferent `derived_from`/`co_activated` glial trace, residual
surprise and confidence, and promotes a row only when every gate passes. A
promotion writes `memory_tier='slow'`, `promotion_score` and the slow default
decay rate; pinned and slow rows are never touched, `shadow`/`off` is a no-op,
and **no claim file is ever committed** (the `.ibis/claims/` file still needs an
explicit `memory_bootstrap_git_store`).

> Residual surprise: the DDL default stays `1.0` for legacy rows. In
> `mode=enforce` the ingest hook initializes a new row's `residual_surprise`
> from its first event's surprise, so a low-surprise memory is not permanently
> unpromotable; the daily decay sweep (T3.5) lowers it by `residual_gamma`
> (0.8) on later accesses.

### Daily decay sweep (WQ-9 T3.5)

In `mode=enforce` with `memory.dynamics.decay_sweep.enabled=true`, the same
daemon-owned maintenance loop runs one sweep per day (marker
`system:maintenance.decay_sweep_last_run_at`; 86 400 s). The sweep is
incremental and idempotent: each `memory`/`reasoning` row decays its
materialized `relevance_weight` from the **most recent** of
`last_accessed_at`/`last_decay_at`/`created_at`, then moves `last_decay_at`
forward, so a second run in the same day is a no-op and an older access stamp
cannot re-apply the decay. Pinned rows materialize `1.0`; slow rows are floored
at `0.60` and never go stale; fast/medium rows become `stale` only when the
structural-adjusted weight (changed `0.25` / deleted `0.0` / unknown `0.75`)
falls below the tier floor. The same pass folds `memory_access` into
`access_count` (max of the stored lifetime count and the retained-log count, so
the 90-day retention cannot lower it) and the newest `last_accessed_at`, decays
`residual_surprise` by `residual_gamma`, and ages `co_activated`/`derived_from`
edges from their own `last_decay_at` anchor (weight and glial trace from
separate anchors, so a re-activation does not double-age the trace). Rows are
processed in 500-row transactions. `shadow`/`off` is a no-op; rollback is
`decay_sweep.enabled=false`. The 10k-row latency gate is 2.0 s on the reference
machine; this machine measures ~2.07–2.11 s (tracked in the T3.5 evidence as a
residual).

### MCP payload budgets and additive fields (WQ-9 T4.2)

In `mode=enforce`, the memory read surfaces are bounded by
`memory.dynamics.payload_budget`: `memory_search_max_tokens` (default 2000),
`session_context_max_tokens` (4000) and `memory_expand_max_tokens` (4000). The
estimate is `ibis_ai::types::estimate_tokens` over title+content plus a fixed
envelope; the cut is whole-item from the ranked tail, at least one hit is
always kept, and the response carries `truncated` + `omitted_count` (or the
session `budget{tokens,truncated,omitted_count}`). `memory_export` remains
unbounded. Off/shadow is a no-op, so the pre-T4.2 payload shape is preserved.

The additive surface: `memory_search` accepts `tier`, `min_weight`,
`include_dynamics` and `session_id`; `memory_list` accepts `tier`;
`memory_add`/`memory_update` accept `tier`/`pin`/`decay_rate`;
`load_session_context` accepts `session_id` and returns `session_id`,
`tiers{fast,medium,slow}` and `budget` (its `decisions` view is derived from the
same single search); `capture_observation` accepts `turn_id`/`anchor_refs`;
`memory_consolidate` accepts `mode`/`cluster_id`; `memory_export`/`memory_import`
accept `include_dynamics` (import preserves tier/pin/decay and recomputes
surprise/momentum). Every field is additive and defaulted, so old clients keep
decoding. `memory_search`/`load_session_context` record their top hits into the
process-local access buffer under `session_id`, feeding the `memory_access`
evidence used by the invariance promotion; `ask_project` recording remains a
later task.

## Product health (WQ-14 T0.1)

`health.*` is the contract for the product telemetry collector (WQ-14). T0.1
ships only the types, the closed metric vocabulary and the config block: no
collector, no DB write and no MCP surface are active yet. The owner decision D3
sets `health.enabled=true` and `health.advice.mode=auto_safe` from day one; the
rollback levers are config-only.

```jsonc
"health": {
  "enabled": true,
  "light_secs": 60,                 // clamp 30..3600
  "full_secs": 900,                 // clamp 300..86400
  "rollup_secs": 86400,             // clamp 3600..604800
  "retention_days": 30,             // clamp 7..365
  "snapshot_retention_days": 7,     // clamp 1..90
  "query_timeout_ms": 2000,         // clamp 250..10000
  "max_projects": 50,               // clamp 1..200
  "advice": {
    "mode": "auto_safe",            // off | advise | auto_safe
    "dry_run": false,
    "cooldown_secs": 3600,          // clamp 60..86400
    "max_per_day": 20,              // clamp 1..1000
    "auto_ingest": true,
    "auto_ingest_max_per_day": 3,   // clamp 0..100
    "rules": {}                     // per AdviceRuleId overrides
  },
  "notify": {
    "resource": true,
    "session_start": true,
    "tool_footer": true,
    "footer_severity": "error"
  }
}
```

- **Fail-safe enums.** An unknown `advice.mode` degrades to `advise` with a
  warning (never silently to `auto_safe`); an unknown `footer_severity`
  degrades to `error`. Out-of-range numbers are clamped with one warning each,
  like `memory.dynamics`.
- **Closed vocabulary.** `MetricName` (`crates/ibis-core/src/health.rs`) is an
  enum: an unknown metric name is rejected by serde. Unit and default scope
  are derived from the name; label keys are a closed enum. The snapshot
  payload is a map of closed sections to `MetricSample` lists, so a probe
  cannot put query text, memory content or a path in the payload by
  construction.
- **Rollback.** `health.enabled=false` stops the collector and the writes;
  `health.advice.mode=off` disables advice/actions; `dry_run=true` logs the
  action plan only. The tables are additive and may stay with the feature off.
- **Parity.** `config_master.json` carries the same defaults and
  `config_master_matches_health_defaults` fails if code and sample config
  drift.

### L0 counters (T1.1)

`ibis_ai::Metrics` is a process-wide, in-memory counter set: MCP tool
calls/errors/latency, search calls/zero-result/recall hits, `memory_expand`
calls, and AI calls/errors/fallbacks/tokens/latency. `MeteredProvider` wraps the
search AI adapter; the MCP dispatch records one tool sample per call. The
histograms are fixed-bucket (no allocation on the hot path), and the counters
are flushed by the `health` collector after a committed snapshot write.
There is no I/O on the request path; rollback is `health.enabled=false` (the
collector stops flushing, the in-memory counters stay harmless).

### CLI (T0.2)

```bash
ibis doctor [--json] [--project <name>] [--section <memory|usage|efficacy|storage|git|ai|runtime>] [--out <path>]
ibis status [--json]
ibis dynamics report [--since 14d] [--json] [--out <path>]
```

- **Read-only by construction.** Every probe is a `SELECT`/`RETURN`; the only
  external command is a read-only `git rev-list`/`git log` for the ingest-lag
  metric. There is no DDL, no `UPSERT`, no task enqueue and no cache write.
- **Connection overrides.** `--url`, `--ns`, `--db`, `--user`, `--pass`
  override the loaded config for a one-off probe (same shape as
  `ibis memory conflict`). The defaults come from `Config::load()`.
- **Exit codes.** `0` ok, `1` degraded/disabled, `2` error or usage. This makes
  `ibis doctor` usable in CI.
- **Fail-open.** A failing probe becomes a `warning` and `status=degraded`; a
  DB-down probe becomes `status=error` with the filesystem metrics still
  populated. `health.enabled=false` returns `status=disabled` without touching
  the DB.
- **Sections.** T0.2 populates `memory`, `storage`, `git`, `ai`, `runtime` and
  the filesystem counters. `usage` and `efficacy` stay empty until the L0
  counters (T1.1) and the collector (T1.3); the text report simply omits empty
  sections.
- **`ibis dynamics report`** reads `memory_access`, `co_activated`, `memory`
  and `task` over the `--since` window (default 14d) and prints counts, tier
  distribution, access distribution, co-activation weights, decay/reflection
  counters and average surprise/momentum. It prints memory ids only, never
  titles or content.

### MCP tool, resource and HTTP (T1.4)

The collector's latest persisted snapshot is exposed on four read-only
surfaces. None of them runs a probe on the request path; every read is a
`SELECT` of the newest `health_snapshot` row (plus `health_advice` when
present), bounded by `health.query_timeout_ms`.

- **`system_status` (64th MCP tool).** Arguments: `project_name` (optional;
  empty = global), `section`
  (`summary|memory|usage|efficacy|storage|git|ai|runtime|advice|all`, default
  `summary`), `format` (`json|text`, default `json`), `limit` (max advice,
  default 5, clamp 1..50). The output is the filtered `HealthSnapshot`
  header + sections (or a compact `summary`), the advice list and warnings.
  It is annotated `readOnlyHint: true`. `health.enabled=false`, a missing
  snapshot or a DB error returns `status=disabled` with the last available
  snapshot and content-free warnings — never an MCP error.
- **`ibis://health` and `ibis://health/{project}`.** Global snapshot + global
  advice, and the project snapshot + project advice. Both are listed in
  `resources/templates/list` (global also in `resources/list`) and support
  `resources/subscribe` / `subscriptions/listen`. The collector fires
  `notifications/resources/updated` only on a new `warn`/`error` advice or a
  status change, at most once per 60 s per scope, coalesced; `info` advice
  never fires and no subscribers is a no-op.
- **Session start.** `load_session_context` adds an optional `health` block
  (worst status, at most 3 `warn`/`error` advice rows with rule, message and
  action, ≤ 200 tokens). Any error/missing snapshot/`health.enabled=false`
  yields no block: the session payload is never failed by health. See
  [memory_layer.md](memory_layer.md).
- **HTTP.** `GET /api/v1/health` is the cheap liveness payload
  (`{status, checks:{db,sidecar,ai}, version, uptime_secs}`, no counts) and
  the only path in the mux auth allowlist. `GET /api/v1/health/report` is
  authenticated by the same loopback/credential trust check as the rest of
  the mux and returns the full snapshot + advice. Both are mounted beside
  `/api/v1/runtime/status`; project data is never exposed unauthenticated.

### Advice engine and lifecycle (T1.5)

The collector evaluates the 11 shipped rules from
`crates/ibis-server/src/health/rules.rs` on every committed snapshot. Rules
are data: severity, scope, trigger/clear thresholds, the consecutive-sample
window, cooldown, per-rule budget, `auto_safe`, action metadata and message
live in the table. `health.advice.rules.<id>.*` overrides `enabled`, `mode`,
`cooldown_secs`, `max_per_day`, and the primary `trigger`/`clear` threshold;
`health.advice.max_per_day` is the global rolling-24 h cap.

- **Hysteresis.** A rule opens after `window` consecutive trigger samples and
  closes only after `clear_window` consecutive samples below every clear
  threshold. A close expires the open advice.
- **Dedupe.** `dedupe_key = sha256(rule|scope|project|window)[..32]`; the row
  id is `health_advice:<dedupe_key>`. A second evaluation of the same bucket
  updates evidence/message/action, never duplicates. A new daily bucket
  expires the previous open advice for the same `(rule, scope, project)`.
- **Cooldown/budget.** No new bucket opens before the rule cooldown or when
  the global/per-rule 24 h budget is exhausted; the previous open advice is
  updated instead so the issue stays visible.
- **State.** `system:health.health_state` carries `dry_run` plus one entry per
  `rule|scope|project`: `last_value`, `last_fired_at`, `cooldown_until`,
  `window_start`, `confidence` (1.0 until the T2.1/rollup outcome loop),
  `active`, `consecutive`, `clear_consecutive`.
- **Lifecycle.** `health::advice::{acknowledge,dismiss,apply,expire}` update
  `health_advice` by `dedupe_key` with `updated_at`; `apply` also writes
  `applied_at` and the `outcome` audit (`before`/`after`/`delta`/`verdict`/
  `applied_by`). `expire_stale` closes open rows whose `expires_at` passed and
  runs in the rollup. T2.2 adds the CLI/HTTP/Settings wrappers and the optional
  user audit `note`; see below.
- **Modes.** `health.enabled=false` stops the collector and every write;
  `health.advice.mode=off` writes no advice and hides the persisted rows on
  `system_status`, the resources and session-start; `advise` creates advice
  without auto-safe action metadata; `auto_safe` includes the whitelisted
  action metadata plus `dry_run`. T1.5 executes no action (T2.1 does).
- **Notifications.** The T1.4 notifier is the only path: a new `warn`/`error`
  advice, a snapshot status change or an advice lifecycle change
  (`dedupe_key:status` signatures, including removal from the open set) fires
  at most once per 60 s per scope, coalesced; `info` never fires and no
  subscribers is a no-op.
- **Content-free.** Evidence is a closed-metric number map; messages are
  templates over closed metric names and the known project label. Snapshot
  warnings are never copied into advice.
- **Probe coverage.** `storage_growth`, `review_backlog`, `stale_index`,
  `ai_degraded`, `task_stuck`, `db_latency` and `log_unbounded` are fed by the
  current light/full probes (`storage.db.growth_7d.ratio` is injected by the
  engine from the 7-day `storage.db.bytes` history). `capture_noise`,
  `dead_memory`, `ingest_failure` and `dynamics_shadow_stale` are defined with
  their closed metrics but stay dormant until the efficacy/ingest/dynamics
  probes populate them; the four additive metrics are
  `efficacy.capture.review_count`, `runtime.ingest.failures_24h`,
  `dynamics.shadow.age_days` and `dynamics.shadow.events`.

### `auto_safe` executor (T2.1)

The collector runs the executor after a committed snapshot + advice evaluation
and before the resource notification (`health/actions.rs`). It is bounded and
fail-open: at most 5 advice per tick, a 30 s per-action timeout, one
incremental ingest per tick, and every DB error becomes a warning/report rather
than a crash. It never runs on the request path.

**Whitelist (only these five).** The action comes from the advice row; the
rule must be `auto_safe` and the action must belong to that rule's family:

| Action | Effect |
|---|---|
| `prune_expired_caches` | `DELETE` `embedding_cache` / `llm_response_cache` past `ai.embedding.disk_cache_ttl_secs` / `ai.response_cache.ttl_secs` |
| `prune_access_log` | `DELETE` `memory_access` past `memory.dynamics.access_log.retention_days` |
| `prune_health_samples` | `DELETE` `metric_sample` / `health_snapshot` past `health.retention_days` / `health.snapshot_retention_days` |
| `requeue_expired_tasks` | `UPDATE task` for `running` rows with an expired lease, `recoveries < tasks.max_recoveries`, `cancel_requested=false` |
| `incremental_ingest` | enqueue one stale project through the existing `ProjectIngestionManager` |

`storage_growth` owns the three storage-prune kinds; `task_stuck` owns requeue;
`stale_index` owns incremental ingest. `HealthActionKind::Manual` is never
executed. The T1.5 evaluator emits `prune_expired_caches` for
`storage_growth`; the access-log and health-sample prunes are accepted for the
same rule (manual/legacy advice rows) and are exercised by the live suite. The
daily collector rollup still owns the health-sample retention independently.

**Preconditions (all must hold).** `health.enabled=true`,
`health.advice.mode=auto_safe`, `health.advice.dry_run=false`, the resolved
rule is enabled and `auto_safe` with `confidence >= 0.3`, the advice is
`open`/`acknowledged` and not expired, and `system:health.health_state` says
the rule is active. DB-contending actions (prunes/ingest) defer while a `task`
is `running`; the requeue action is exempt. The heavy count is re-read per
candidate, so a requeue earlier in the same tick lets the following prunes run.
Incremental ingest also requires `health.advice.auto_ingest=true`, fewer than
`auto_ingest_max_per_day` applied `stale_index` advice in the last 24 h, one
repo per tick, and a resolved workspace/repo id.

**Audit.** A successful action transitions the advice to `applied` (only from
`open`/`acknowledged`), stamps `applied_at`, and writes
`outcome={metric,before,after,delta,verdict,applied_by:"auto_safe"}`; `delta`
is recomputed from `before`/`after`. One content-free `health_action` log line
(target `health`) carries rule, action, outcome, duration, rows and the known
project key. Prunes/requeue audit `health.action.rows` (the rows the action
touched); incremental ingest audits `git.ingest_lag_commits` with
`verdict=unknown` because the effect is measured by the +1/+7 day rollup. The
advice lifecycle makes a second run a no-op, and the SQL predicates are
idempotent on the same state.

**Kill switch / dry-run.** `health.enabled=false` -> no collector and no
action; `health.advice.mode=off` -> no advice and no action;
`mode=advise` -> advice without action metadata and no action;
`dry_run=true` -> the planned rows are counted and logged (`outcome=dry_run`),
no mutation and no `applied` status. A skipped/failed/dry-run advice is
retried at most every 5 minutes per process to avoid log storms.

**Never automatic.** No delete/supersede/archive of `memory`, no
accept/archive of pending review, no `memory.dynamics.mode` change, no config
or provider change, no log rotation, no compaction/vacuum, and no cancellation
of a running task (only requeue of an expired lease). The only memory-adjacent
table the executor writes is the `memory_access` observability log.

### Settings Health tab and advice CLI (T2.2)

The Settings SPA (`crates/ibis-settings/assets/web/`, served at `/settings/`)
has a **Health** tab and the CLI has `ibis health advice …`. Both read the
persisted snapshot/advice rows; the only writes are explicit advice lifecycle
actions. `apply` here is the **manual** path: it records
`status=applied`, `applied_at`, `applied_by="manual"` and an outcome with the
primary evidence value (`before == after`, `verdict=unknown`) and **never
executes the action**. Execution remains owned by the T2.1 `auto_safe`
executor; the rollup measures the real +1/+7 day outcome.

**Settings Health tab.** Status card (worst status + generated_at/role/version/
uptime/warnings), summary cards (DB latency, memory current, pending review,
AI calls/errors, tasks queued/running/failed, DB size), a bounded
`metric_sample` sparkline (default `memory.current.count`, 7 days, max 96
points), and the open advice list with **Accept / Dismiss / Apply**. An
optional one-line note is prompted and stored as user audit metadata
(`health_advice.note`, max 500 chars; never collector-generated).
`health.enabled=false` renders the disabled banner, disables **Run probe now**
and writes nothing. `health.advice.mode=off` hides the advice list and the
action endpoints return `409 advice_off`. In plugin-only mode the ephemeral
settings server has no health routes: the tab shows a start-the-daemon hint
instead of an error. **Run probe now** performs one
bounded light probe (configured `health.query_timeout_ms`, capped at 2 s) and
persists the snapshot + samples; it never runs the full probe, the advice
evaluator or `auto_safe` on the request path.

**HTTP (authenticated by the mux trust check; only `/api/v1/health` is public).**

| Route | Payload |
|---|---|
| `GET /api/v1/health/advice?status=&severity=&rule=&project=&limit=` | `{advice, count, advice_enabled, warnings}`; default `status=open`, `status=all` includes terminal rows, `limit` clamp 1..200 |
| `POST /api/v1/health/advice/{id}/ack\|dismiss\|apply` | body `{"note":"…"}`; `{id, action, changed, status, note}`; 404 unknown id, 409 disabled/off, 503 DB |
| `GET /api/v1/health/trend?metric=&days=&limit=` | `{metric, unit, points:[{at,value}], count, warnings}`; closed `MetricName`, `days` clamp 1..30, `limit` clamp 2..500 |
| `POST /api/v1/health/probe` | one bounded light probe + snapshot refresh; 409 disabled, 503 DB/timeout |

**CLI.**

```bash
ibis health advice list [--status open|acknowledged|applied|dismissed|expired|all] \
  [--severity info|warn|error] [--rule <id>] [--project <name>] [--limit 1..200] [--json]
ibis health advice ack|dismiss|apply <dedupe-key> [--note <text>] [--json]
```

- The id is the 32-hex `dedupe_key` shown by `list` (the optional
  `health_advice:` prefix is accepted).
- `list` defaults to `status=open`; `--project` keeps the project rows plus
  global rows (global advice applies to every project).
- Exit codes: `list` **0** at least one row, **1** no rows; lifecycle **0**
  changed, **1** unknown id/already terminal/no change; **2** usage or DB
  error. This keeps the command usable in CI.
- `apply` records the manual audit only (see above). It does not run
  `prune_*`, `requeue_expired_tasks` or `incremental_ingest`.
- The CLI is a surface too: `health.enabled=false` and
  `health.advice.mode=off` return no rows and refuse lifecycle writes (exit 1
  with the reason), matching the HTTP/Settings behavior.
- `--note` is explicit user audit metadata, one line, ≤ 500 characters; it is
  never written by the collector and is not a metric/log payload. The note is
  shown on the explicit Settings/CLI surfaces only: `system_status`,
  `ibis://health`, session-start and the VS Code report strip it, so the
  LLM-facing payload stays content-free.

**VS Code.** A second status bar item (`Ibis Health`, setting
`ibis.health.enabled`, poll `ibis.health.pollIntervalSecs`) shows the worst
severity (`ok|degraded|error|disabled`) plus the open advice count. It derives
the authenticated report URL from the existing `ibis.runtime.mcpUrl` /
`IBIS_MCP_URL` (no hard-coded localhost) and fails open: an unreachable or
untrusted report shows `Ibis health` with the reason in the tooltip, never a
toast. **Ibis Assistant: Health Report** opens a quick pick with the status,
summary and advice; in `spawn` mode it falls back to the `system_status` MCP
tool. The memory tree's pending-review badge is untouched; the advice count is
integrated in the health item.

Evidence: [2026-11-30-wq14-t22-evidence.md](planning/2026-11-30-wq14-t22-evidence.md).

### Metrics export and daily rollup (T2.3)

`crates/ibis-server/src/health/{http,rollup}.rs`. The export is a read-only
projection of `metric_sample`; the rollup is the daily maintenance job that
also closes the advice outcome loop. Neither runs on the request path except
for the bounded export read.

**`GET /api/v1/metrics` (authenticated).** It is mounted by the health router
and stays behind the same loopback/credential trust check as `/report`; it is
**not** in the mux `AUTH_ALLOWLIST` (only `/api/v1/health` is public).

| Query | Behaviour |
|---|---|
| `format=json` (default) | `{generated_at, samples:[{name,value,unit,scope,project,labels,sampled_at}], count, warnings}`; `project`/`labels` omitted when empty |
| `format=prometheus` | `text/plain; version=0.0.4`: one `# HELP`/`# TYPE <name> gauge` pair per metric (sorted), one line per latest series, `scope` + optional `project` + closed labels; label values escaped and length-capped |
| `name=<metric>` | closed `MetricName`; unknown = 400 |
| `scope=global\|project` | closed `HealthScope`; unknown = 400 |
| `project=<key>` | exact normalized project key |
| `since=30s\|5m\|1h\|7d\|30d` | window clamped 60 s..30 d (plain seconds accepted) |
| `limit=1..5000` | newest rows, returned ascending with a stable tiebreaker |

The Prometheus exposition keeps the **latest sample per series** (a scrape
never contains a duplicate time series). Every key is the closed metric/label
vocabulary; unknown metric names and label keys are dropped, so a legacy row
cannot inject query text, memory content or a path. A missing DB or
`health.enabled=false` returns an empty payload with a content-free warning
(Prometheus: `# no samples`).

**Daily rollup.** `health::rollup::run` runs on the collector cadence
(`health.rollup_secs`, default 24 h) under the existing `health` lease and a
120 s budget. It is fail-open (the collector logs and continues) and
idempotent:

1. **Day statistics.** A bounded rolling-24 h read of `metric_sample` (hard
   cap 100 k rows, warning when hit) produces `min/max/mean/p50/p95/last` per
   closed metric name. The 30-day trend keeps the six Settings headline
   metrics (`memory.current.count`, `memory.pending_review.count`,
   `storage.db.bytes`, `runtime.db.latency_ms`, `usage.tool_calls.count`,
   `ai.errors.ratio`) as daily UTC means.
2. **Deltas.** For every metric present today, the oldest sample in the 7-day
   and 30-day windows gives `d7`/`d30`, `delta_7d`/`delta_30d` and
   `ratio_7d`/`ratio_30d` (absent for a zero baseline). `storage.db.bytes`
   also yields `growth_7d_ratio`/`growth_30d_ratio`, the
   `storage.db.growth_7d.ratio` value.
3. **Retention.** `metric_sample` past `health.retention_days` (30 d),
   `health_snapshot` past `health.snapshot_retention_days` (7 d), terminal
   `health_advice` (`applied`/`dismissed`/`expired`) past 90 d, and stale open
   advice (`expires_at`) are deleted. The config values are clamped again in
   SQL (7..365 / 1..90); a second run deletes 0.
4. **Outcomes.** Applied advice due at +1 day and +7 days is measured against
   the rule's primary metric (`health.action.rows` is a direct-effect audit
   metric, so the rule evidence metric is used instead). The row outcome is
   updated with `before/after/delta/verdict/stage/measured_at/applied_by`;
   the verdict uses a 2 % relative deadband with "lower is better" semantics.
   The stage marker (`1d`/`7d`) makes a repeated rollup a no-op; a missed +1 d
   stage is superseded by the +7 d stage.
5. **Confidence.** `health_state.rules.<rule|scope|project>.confidence` moves
   +0.05 improved, -0.02 unchanged, -0.10 worse, clamped 0..1. Below 0.3 the
   T2.1 executor already skips the action (`MIN_CONFIDENCE`), so an
   `auto_safe` rule degrades to `advise` while the advice stays visible. The
   rollup records the below-0.3 rule keys in `health_state.rollup.degraded_rules`.

The rollup writes one transaction: the outcome `UPDATE`s, the
`health_state.rollup` block plus `last_rollup_at`, and the retention
statements. `HealthAdviceState` carries the additive `rollup` block and the
advice evaluator preserves it when it rewrites `health_state` every tick.
`GET /api/v1/health/report` (section `all`) and `ibis://health` include
`rollup` (`metrics`, `deltas`, `trend`, growth ratios, degraded rules); the
Settings sparkline can request the persisted daily series with
`GET /api/v1/health/trend?metric=...&source=rollup` (default `source=raw`).

Rollback is unchanged: `health.enabled=false` stops the collector (no rollup,
no writes); the tables and the additive `health_state.rollup` remain readable.
Content-free: closed metric names, numeric statistics, UTC day strings and
rule-state keys only.

Evidence: [2026-11-30-wq14-t23-evidence.md](planning/2026-11-30-wq14-t23-evidence.md).

### Hardening, failover and soak (T3.1, partial)

T3.1 hardens the content-free boundary and prepares the release soak. It is
**partial**: the 24 h soak is time-gated and has not run yet; the bounded
10-minute smoke is recorded in the evidence.

- **Content-free at the boundaries.** `HealthSnapshot::sanitize` and
  `HealthAdvice::sanitize` (in `crates/ibis-core/src/health.rs`) redact
  SQL/query bodies, absolute paths and URLs, collapse control characters and
  cap warnings/messages. Metric label values are closed tokens: `kind` is the
  `memory_kind` allowlist, `rule`/`section` are parsed, project keys are
  bounded slugs, and tool/table/name/status labels reject dots (a file name
  cannot masquerade as a known name). The sanitizer runs on the `health_snapshot`
  write and read paths, on `health_advice` reads and on the Prometheus label
  renderer. Probe warnings are stable strings (no raw driver errors); the
  health logs use `health::safe_error` (redacted). `system_status` rejects an
  unknown `project_name` without echoing it; a resource/HTTP project argument
  must be a safe slug and falls back to global otherwise.
- **Content-free audit.** `crates/ibis-server/tests/health_content_free_test.rs`
  seeds query/content/path/file/action markers in memory content, task params,
  a corrupt metric label, a corrupt snapshot and corrupt advice rows, then
  scans the persisted snapshot, metric series, Prometheus exposition,
  `system_status`, `ibis://health[/project]`, session-start and the HTTP
  responses. The test passes live; no marker reaches a surface.
- **Team-server failover.** `live_health_failover` runs two `TopologyRuntime`s
  on one store with distinct owners: A holds the `health` lease and collects;
  B reads the same snapshot/advice and writes nothing. A's duty token is
  cancelled (the collector stops while A still owns the lease); A releases the
  lease; B's runtime does not auto-acquire a released lease (the topology
  resolves leases at boot), so B restarts and takes the lease over, then
  continues collecting. Single-writer is the `health` duty/lease; takeover is
  the production restart/reacquire path, not a live poll.
- **Rollback drill.** `live_health_rollback` exercises every lever on a scratch
  4.0.0 store: `health.enabled=false` (no collector, no snapshot/metric/advice
  writes, disabled surfaces), `advice.mode=off` (no advice/action),
  `advice.mode=advise` (advice with no auto-safe action), `dry_run=true`
  (planned prune, no mutation, no `applied`), the `auto_safe` positive control
  (prune + `applied_by=auto_safe`) and
  `memory.dynamics.access_log.enabled=false` (no `memory_access` writer; the
  same path with `enabled=true` writes one row). Row counts/ids are recorded
  before/after each lever in the evidence.
- **Soak.** `scripts/wq14-t31-soak.ps1` starts an isolated 4.0.0 sidecar,
  sets `IBIS_SOAK_SECS` (default 86400, `-Smoke` 600) and runs
  `live_health_soak`. The test runs the real collector light/full/rollup,
  bounds `metric_sample`/`health_snapshot` growth, asserts no advice storm,
  measures light p95 < 50 ms and full p95 < 2 s, and drills DB-down recovery
  with a flaky executor (no crash; writes resume). The 24 h run is the
  remaining release gate.

Evidence: [2026-11-30-wq14-t31-evidence.md](planning/2026-11-30-wq14-t31-evidence.md).

## Plug-and-play keys

Enter API keys in the **wizard** or **Settings UI**; they are stored in `config.json` (plugin data dir when `runtime_mode=plugin`).

Env vars (`GEMINI_API_KEY`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `OPENAI_BASE_URL`, …) are **optional overrides** only when file keys are empty. Do not treat ENV as the happy path.

## CLI

| Command | Behavior |
|---------|----------|
| `ibis config` | Same as `config fast` |
| `ibis config fast` | Detection + preset + optional agent login + embedding choice + keys + local model + paths |
| `ibis config fast --preset <name>` | Non-interactive preset (`local-first`, `free-first`, `subscription-first`, `byok`, `custom`) |
| `ibis config fast --preset "free-first;embedding=ollama"` | Non-interactive with an embedding path (`keep`, `ollama`, `endpoint:<name>`) |
| `ibis config full` | Fast plus DB, legacy embeddings, SMTP, ticketing, timeouts |
| `ibis config show` | Masked summary + `/settings` URL |
| `ibis config recommend` | JSON from SettingsEngine |

First launch with no `config.json` runs **fast**. The non-interactive form never
prompts and is the CI entry point.

## Settings UI

Same static app for:

- Personal / server HTTP: `http://127.0.0.1:<port>/settings/`
- Cursor / plugin stdio: command **Ibis: Open Settings** → MCP `settings_open_ui` (ephemeral loopback exchanges a one-shot `?token=` for a same-site session cookie so CSS/JS/API requests succeed)
- VS Code **Ibis: Open Settings** probes personal HTTP, else calls MCP `settings_open_ui` through ide-host
  - Reuses personal `/settings/` when reachable on loopback
  - Otherwise starts an **ephemeral** `127.0.0.1:<random>` listener with a one-shot `?token=` (plugin mode only)

MCP tools: `settings_get`, `settings_apply`, `settings_open_ui`.

Screens: **Onboarding** (guided first run), Overview (probe), **Providers**
(HTTP endpoint registry), **Agents** (vendor CLIs: detection/auth/login/models/
permissions/usage), **Embeddings** (endpoint/model/dimension), **Defaults**
(provider/fallback order/presets), **Migration**, **Diagnostics**,
**Approvals**, the legacy AI mode/keys/local-model form, paths and **Memory**
(browse/filter, personal↔team toggle, JSON export, optional `.ibis/memory/*.md`
projection). See [Settings UX and onboarding](#settings-ux-and-onboarding-wq-8)
for the full matrix.

Memory projection (default off) is stored as:

```json
{
  "memory": {
    "projection_enabled": false
  }
}
```

SurrealDB remains the source of truth; projection is regenerable output only. Full memory operator guide: [memory_layer.md](memory_layer.md).

IDE packaging and shared runtime: [ide_host_and_lm_bridge.md](ide_host_and_lm_bridge.md).

### Durable tasks (E16)

Long `memory_consolidate` passes run under a durable task envelope in SurrealDB (the `task` table). Knobs:

```json
{
  "tasks": {
    "lease_secs": 30,
    "heartbeat_secs": 10,
    "max_recoveries": 3,
    "retention_days": 30
  }
}
```

Clamps live in `TaskPolicy` (lease 10-600s, heartbeat 1-lease/2, recoveries 1-10, retention 1-365 days). A crashed owner is reclaimed after the lease; the pass resumes from the checkpoint and does not re-spend summaries. The tool returns the task id and never double-spawns; task rows are readable via the `ibis://tasks` resources.

### OpenTelemetry (F17, opt-in)

The exporter is compiled only with `--features otel` and is off by default:

```json
{
  "telemetry": {
    "otlp": {
      "enabled": false,
      "endpoint": "http://127.0.0.1:4318",
      "protocol": "http/protobuf",
      "service_name": "ibis",
      "sample_ratio": 0.1,
      "headers": {}
    }
  }
}
```

Only span names, provider/route hints, model knobs, token counts and outcomes leave the process (`mcp.tool`, `ai.generate`, `ai.embed`, `memory.consolidate`); project names are reduced to their basename, so absolute paths are never exported. Prompts, memory content and provider error messages are never exported. `headers` can carry collector credentials - keep them out of committed config. Feature off plus `enabled: true` logs one explicit warning; the default build does not link the OTel stack.

### Harness profiles (G20)

Per-host behavior without changing the tool surface:

```json
{
  "harness": {
    "default": { "sampling": "auto", "hidden_tool_groups": [] },
    "profiles": [
      {
        "match": ["copilot"],
        "name": "copilot",
        "sampling": "never",
        "hidden_tool_groups": ["settings"]
      }
    ]
  }
}
```

`match` is a case-insensitive substring on `clientInfo.name`; the first profile wins, unknown clients get `default`. Groups (case-insensitive): `ticketing`, `settings`, `optimize`. Default = current behavior (no hidden groups, sampling `auto`). Hiding `settings` also hides `settings_open_ui`, which the VS Code "Open Settings" command, the Cursor Status/Settings commands and the Copilot status skill call - do not combine that profile with those surfaces. `sampling: never` removes the MCP sampling leg and the chain falls back to lm_bridge/ollama. The per-surface wiring matrix is [harness/profiles.json](../harness/profiles.json).

## Runtime topology (WQ-10 T0.2, config-only)

**Status: config only, default-off.** WQ-10 T0.1 falsified hypothesis H1: two
real ibis clients against one SurrealDB 4.0 produced `memory_add` transaction
conflicts (3.4% and 36.5% write errors) because the executor retry predicate
does not match SurrealDB 4.0's "failed transaction" wording. T1.1 (remote DB
gating: no sidecar, no download, no ledger) is therefore resized/dropped until
that is fixed and H1 is re-measured. The keys below only record the intended
topology; at their defaults they change no behavior, and no runtime path reads
them yet.

```jsonc
"db": { "mode": "embedded", "required": true },
"runtime": {
  "role": "all",
  "worker": { "duties": ["consolidation", "notifications", "polling", "batch", "indexing", "health"] },
  "auto": { "capabilities": [], "allow_heavy": false, "affinity": { "repos": [] } }
}
```

| Key | Default | Values / behavior |
|-----|---------|-------------------|
| `db.mode` | `embedded` | `embedded` (current sidecar) or `remote` (externally managed SurrealDB; inert until T1.1). Unknown values warn and fall back to `embedded`. |
| `db.required` | `true` | With `mode=remote`: `true` fails the boot when the DB is unreachable, `false` degrades. Inert with `embedded`. |
| `runtime.role` | `all` | `mcp` \| `ingest` \| `worker` \| `all` \| `auto`. Unknown values warn and fall back to `all`. |
| `runtime.worker.duties` | all six | Any subset of `consolidation`, `notifications`, `polling`, `batch`, `indexing`, `health`. An explicit `[]` means "no duties". Unknown names are dropped with a warning; if every entry is unknown the full default list is used. |
| `runtime.auto.capabilities` | `[]` | Any subset of `mcp`, `worker`, `ingest`; only meaningful for `role=auto`. Unknown names are dropped with a warning. |
| `runtime.auto.allow_heavy` | `false` | Opt-in for CPU/GPU-heavy duties on this host. |
| `runtime.auto.affinity.repos` | `[]` | Repos this host prefers to index/consolidate. |

The legacy flat `db_url`, `db_namespace`, `db_database`, `db_user` and
`db_password` keys remain authoritative for the connection and are unchanged;
`db.mode` only declares who owns the server process.

Environment overrides fill **only default values**. A file value equal to the
default is indistinguishable from an omitted key and is overridden; any
explicit non-default value (including an empty duties list) wins:

| Variable | Fills | Notes |
|----------|-------|-------|
| `DB_MODE` | `db.mode` | `embedded` \| `remote`; unknown values warn and are ignored. |
| `RUNTIME_ROLE` | `runtime.role` | `mcp` \| `ingest` \| `worker` \| `all` \| `auto`; unknown values warn and are ignored. |
| `RUNTIME_DUTIES` | `runtime.worker.duties` | Comma-separated; unknown names warn, an all-unknown list falls back to the default six. |
| `SURREAL_URL` | `db_url` | Pre-existing, unchanged. |

All topology keys are read at boot; a change requires a restart.

**WQ-14 `health` duty.** `health` is a light, non-heavy duty: `role=auto` runs it
without `allow_heavy`. It starts only when `health.enabled=true` and the
role/duty/lease allow it, then writes `health_snapshot` + `metric_sample` on
the light (60 s) / full (15 min) / rollup (24 h) cadences. The `health` lease is
the single-writer guard on a team server. Rollback: `health.enabled=false`
(collector and surfaces off, no writes).

## Log ingestion (WQ-11)

The async path is opt-in: `log_ingestion.http.mode=sync` keeps the legacy
`POST /api/v1/logs/upload` path exactly as before (one shared key, synchronous
analysis); `mode=async` mounts `/api/v1/logs/ingest`, `/stream` and `/stats`
(T1.1). `spool.mode=direct` writes no spool; `spool.mode=spool` writes durable
`.ready` batches for a single drainer (T1.2/T1.3). The `coordination` block
(T1.4) is on by default and is the rollback flag for duplicate suppression.

```jsonc
"log_ingestion": {
  "http": { "enabled": false, "api_key": "", "mode": "sync", "keys": [] },
  "polling": [],
  "spool": { "mode": "direct", "dir": "", "quota_bytes": 536870912, "fsync": true, "rotate": "daily" },
  "stream": { "max_batch": 1000, "max_line": 65536, "max_body": 8388608 },
  "version_aware": { "enabled": false, "data_heuristic": false },
  "review": { "enabled": false },
  "naming": { "templates": [] },
  "sink": { "timeout_ms": 5000 },
  "coordination": {
    "idempotency": true,
    "idempotency_ttl_secs": 86400,
    "notification_claim": true,
    "notification_claim_lease_secs": 120
  }
}
```

| Key | Default | Values / behavior |
|-----|---------|-------------------|
| `log_ingestion.http.enabled` | `false` | Legacy switch: enables the upload endpoint. |
| `log_ingestion.http.api_key` | `""` | Legacy shared key (`X-API-Key`). Masked in the Settings API. |
| `log_ingestion.http.mode` | `sync` | `sync` (legacy upload, unchanged) or `async` (batch/stream endpoints; inert until T1.1). Unknown values warn and fall back to `sync`. |
| `log_ingestion.http.keys[]` | `[]` | Additive per-source keys: `{key, project, rate_limit}`; `rate_limit` is requests/minute (`0` = unlimited). Empty = legacy `api_key` only. Keys are masked in the Settings API and redacted in `Debug`. |
| `log_ingestion.spool.mode` | `direct` | `direct` (no spool) or `spool` (`.ready` batches for a single writer, WQ-11 §3.3). Unknown values warn and fall back to `direct`. |
| `log_ingestion.spool.dir` | `""` | Spool root; empty = `<logs_root>/_spool` resolved at use. |
| `log_ingestion.spool.quota_bytes` | `536870912` (512 MiB) | Spool quota; `0` = unlimited. |
| `log_ingestion.spool.fsync` | `true` | fsync each spool file before the `.ready` rename. |
| `log_ingestion.spool.rotate` | `daily` | Active-log rotation: `daily` \| `size` \| `off`. Unknown values warn and fall back to `daily`. |
| `log_ingestion.stream.max_batch` | `1000` | Max events per batch (`0` = unbounded). |
| `log_ingestion.stream.max_line` | `65536` (64 KiB) | Max bytes per NDJSON line. |
| `log_ingestion.stream.max_body` | `8388608` (8 MiB) | Max decompressed request body. |
| `log_ingestion.version_aware.enabled` | `false` | Layered `version_ref` acquisition (WQ-11 §3.5); stays opt-in until H3 is measured. |
| `log_ingestion.version_aware.data_heuristic` | `false` | Layer 5 opt-in: record the branch as a low-confidence version when no explicit/build/header/naming value exists (commit-by-event-time is T2.3). |
| `log_ingestion.review.enabled` | `false` | Source-mapping review queue; the analysis never blocks on it. |
| `log_ingestion.naming.templates[]` | `[]` | Path/file naming templates (for example `{project}/{env}/{service}@{branch}-{date}.log`). |
| `log_ingestion.sink.timeout_ms` | `5000` | HTTP timeout for one sink request. |
| `log_ingestion.coordination.idempotency` | `true` | Dedupe explicit `Idempotency-Key` batches through `log_ingest_batch`: a replay returns the stored 202 (`replayed: true`), a concurrent request gets 409. No-op without a DB. |
| `log_ingestion.coordination.idempotency_ttl_secs` | `86400` | Ledger retention/reclaim window; clamped to 60 s..=7 days. |
| `log_ingestion.coordination.notification_claim` | `true` | Claim pending notification rows (`claimed_by`/`claim_expires_at`) before building the digest; two clients send one digest. |
| `log_ingestion.coordination.notification_claim_lease_secs` | `120` | Claim lease; clamped to 30..=3600 s (must exceed the 30 s SMTP timeout). |

All log-ingestion keys are read at boot; a change requires a restart.

The async endpoint, durable spool, file-first `_ingest` tree, version-aware
review queue and the producer sink (`crates/ibis-log-sink`, CLI
`ibis logs ship`, wire examples) are documented in
[log_ingestion.md](log_ingestion.md). The endpoint accepts
`Content-Encoding: gzip`; the sink uses `log_ingestion.sink.timeout_ms` for
one request. The legacy `/upload` path is unchanged.

**Source identity (WQ-11 T2.1).** Every log file is keyed by
`log_source = (project_key, source_id, version_ref)` and
`log_file = (log_source, file_name)`. `_ingest/<project>/<source>/<file>` keeps
its T1.3 identity; app-owned logs use the project, the file stem as source id
and the basename, so two projects with `app.log` no longer share one offset
record. The re-key is non-destructive: legacy basename rows stay, and their
offset is adopted only when the row still points at the same path.
`log_file.path` is a lookup index, not a unique key.

**Version acquisition (WQ-11 T2.2).** With
`log_ingestion.version_aware.enabled=true` the analyzer resolves `version_ref`
before the identity, in this order: explicit (API/sink/config), build metadata
(`GIT_COMMIT`, `GIT_BRANCH`, `APP_VERSION`, `IMAGE_TAG`, `BUILD_ID`,
`K_REVISION`), log header/banner (first 20 lines), naming template, opt-in
data+branch, project baseline, AI proposal (T2.5, never auto-confirmed). Every
result stores `version_source`, `confidence`, `resolved_commit`, `branch`,
`env`, `host` and `warnings` on `log_source`; a known version is also part of
the `log_file` id, so a new source-version does not rewrite the previous file
record. With the flag off (default) `version_ref` stays empty and both record
ids use the version-less (T1.3-compatible) form.

## Endpoint registry (WQ-8)

`ai.endpoints` is the single surface for reasoning and embeddings. Each entry
is a named endpoint; `ai.reasoning.provider`, the fallback order and
`ai.embedding.endpoint` refer to those names. Legacy `clouds.*` and
`ai.embedding.provider|url|model` stay readable forever and are migrated in
memory (see [Legacy migration](#legacy-migration)).

```jsonc
"ai": {
  "endpoints": {
    "together": {
      "kind": "openai_chat",
      "base_url": "https://api.together.xyz/v1",
      "api_key_env": "TOGETHER_API_KEY",
      "models": { "chat": "deepseek-ai/DeepSeek-V4.1-Flash" },
      "cost": "paid", "origin": "cloud",
      "usd_per_mtok_in": 0.27, "usd_per_mtok_out": 0.4
    },
    "embed-local": {
      "kind": "openai_embed",
      "base_url": "http://127.0.0.1:8081/v1",
      "auth": "none",
      "models": { "embed": "embed-model" },
      "dimensions": 1024, "origin": "local"
    },
    "opencode-free": {
      "kind": "opencode", "backend": "opencode",
      "models": { "chat": "opencode/kimi-k2.5-free" },
      "cost": "free", "origin": "cloud"
    }
  },
  "embedding": { "endpoint": "embed-local", "model": "embed-model", "dimensions": 1024 },
  "reasoning": {
    "provider": "opencode-free",
    "routing": { "cloud_fallback_order": ["opencode-free", "together"] }
  }
}
```

| Kind | Transport | Chat | Embed | Default auth |
|---|---|---|---|---|
| `openai_chat` | HTTP | yes | no | bearer |
| `openai_embed` | HTTP | no | yes | bearer |
| `anthropic_messages` | HTTP | yes | no | header (`x-api-key` + `anthropic-version`) |
| `gemini` | HTTP | yes | yes | query (`key`) |
| `ollama` | native HTTP | yes | yes | none |
| `claude_code`, `codex`, `opencode`, `muse`, `antigravity`, `pi` | agent | yes | no | vendor store |

Rules that matter in operations:

- **Names** are `[A-Za-z0-9._-]{1,64}`. `gemini`, `openai_compat` and `claude`
  are reserved while the matching legacy credentials exist.
- **Credentials:** inline `api_key` (file) wins over `api_key_env`
  (environment). `api_key_env` is a name, not a secret, and is shown verbatim;
  the value is never serialized. Empty credential + auth != `none` makes the
  endpoint unavailable with an actionable diagnostic; assembly skips it.
- **Headers** are static and support `${ENV_NAME}` expansion at provider
  construction. Missing env vars omit the header and add a diagnostic. Secrets
  and header values are masked in `GET /api/v1/settings` and redacted in
  `Debug`.
- **Validation** happens in the engine before the write: unknown kind,
  invalid auth/URL, missing model, missing credential, unknown endpoint,
  invalid fallback order, dimension mismatch, disabled agent backend and
  reserved names are rejected with `{code, field, message, action}`.
- **Reasoning** resolves `ai.reasoning.provider` as an endpoint name first,
  then as a built-in (`hybrid`, `ollama`, `gemini`, `openai_compat`, `claude`,
  `cursor`, `ide_sampling`, `mcp_sampling`, `none`). An unknown name warns and
  disables reasoning; it never panics.
- **Removing** an endpoint that is still referenced by the provider, the
  fallback order or the embedding selection is rejected unless the same patch
  updates the reference.

## Agent backends (WQ-8)

`ai.agent_backends` configures the six vendor CLIs. The on-disk map starts
empty; the effective six-key view is materialized from the built-in defaults.

```jsonc
"ai": {
  "agent_backends": {
    "opencode": {
      "enabled": true, "binary": "opencode", "url": "", "auto_start": true,
      "permissions": { "reasoning": "deny_all", "delegation": "ask" },
      "limits": { "max_concurrent_sessions": 2, "timeout_secs": 180 },
      "delegation": { "enabled": false, "max_turns": 40, "timeout_secs": 3600 },
      "models": { "chat": "opencode/kimi-2.5-free" }
    }
  }
}
```

| Key | Binary | Auto-start | Reasoning | Delegation | Notes |
|---|---|---|---|---|---|
| `claude` | `claude` | false | `deny_all` | `ask` | PTY URL + code login |
| `codex` | `codex` | false | `deny_all` | `ask` | sandbox read-only for reasoning |
| `opencode` | `opencode` | true | `deny_all` | `ask` | `serve` launcher; free tier |
| `muse` | `muse` | false | `deny_all` | `ask` | device-code login |
| `antigravity` | `localharness` | false | `deny_all` | `ask` | harness wheel; the IDE binary is not the runtime |
| `pi` | `pi` | false | `deny_all` | `deny_all` | no approval gate: delegation only with `sandbox=true` |

- **Permissions** are `deny_all | read_only | ask | allow`; the default is
  deny for reasoning and ask for delegation. `deny_all`/`read_only` reject
  before the action; `ask` parks a request in the Approvals queue and denies on
  timeout; `allow` is ungated (the vendor sandbox still applies).
- **Limits** cap concurrent sessions and per-session time; **delegation**
  enables E16 `agent_run` tasks with a turn budget and a run timeout.
- **Authentication lives in the vendor store**, never in `config.json`.
  Settings only shows status/identity/plan where the SDK exposes it.
- **Detection** never installs anything. A missing binary is a normal
  `found=false` state with instructions; version drift is a warning, not an
  error.
- Muse and pi are **excluded from reasoning** (no controllable tool gate);
  they remain available for delegation/onboarding. pi delegation requires an
  explicit sandbox.

## Embeddings and dimensions (WQ-8)

Any endpoint with the `embed` capability can be selected:

```jsonc
"ai": {
  "embedding": {
    "endpoint": "embed-local",
    "model": "embed-model",
    "dimensions": 1024
  }
}
```

- `ai.embedding.endpoint` empty keeps the legacy `provider` path (Ollama
  auto-start/auto-update unchanged).
- `ai.embedding.model` overrides the endpoint's `models.embed` when set;
  otherwise the endpoint model is used.
- `dimensions` is **authoritative** and defaults to 768. It drives the DiskANN
  DDL on a greenfield boot. A later boot with a different dimension is an
  honest error (`EmbeddingDimensionMismatch`), never a silent adoption: restore
  the previous dimension or re-embed the store.
- The settings Embeddings screen shows the store's current dimension read-only
  and warns that the choice is for the lifetime of the store.
- `openai_embed` sends one request per batch (chunked at 64 inputs) and
  validates that every vector has the same non-zero length. `gemini` sends
  `outputDimensionality`; `ollama` uses its native `/api/embed`.

## Settings UX and onboarding (WQ-8)

The same SPA is served at `/settings/` (HTTP) and by the ephemeral loopback
server (plugin/stdio). Screens:

| Screen | What it manages |
|---|---|
| Overview | Probe summary, endpoint/agent/embedding counts, diagnostics count |
| **Onboarding** | Guided first run: detection, preset, optional agent login, embedding path, apply |
| Providers | HTTP endpoints: create/edit/remove, test, model picker, auth/headers, cost/origin/USD, masked secrets |
| Agents | Per-vendor card: detection/version/drift, auth status + login, models, permissions, limits, delegation, usage |
| Embeddings | Endpoint/model/dimension + embedding test + store-dimension warning; legacy `ai.embedding.provider/url/auto_start/auto_update` fields and the Gemini multi-key pool editor (write-only, masked secrets) |
| Defaults | Reasoning provider, explicit fallback order, presets |
| Migration | Legacy banner, preview, one-click migration |
| Diagnostics | Actionable configuration problems, test all endpoints |
| Approvals | Delegated-run approval queue (loopback only) |
| Memory | Existing memory browser/export/share surface |

The guided onboarding is the no-JSON path:

1. **Detection** — Ollama reachability, configured local endpoints, agent CLI
   versions/drift, effective embedding selection.
2. **Preset** — Local first / Free first / Subscription first / Bring your own
   keys / Custom. A preset creates or enables the endpoints it names and
   writes the explicit fallback order; it never invents credentials.
3. **Agent login (optional)** — pick a detected CLI, start the vendor flow,
   open the URL/paste the code, or skip and finish later in Agents.
4. **Embedding path** — keep current, Ollama on this PC (a local registry
   endpoint), or a registered embedding endpoint with model and dimensions.
5. **Apply** — one validated `POST /api/v1/settings/preset` call
   (`{preset, embedding?, endpoints?}`). The server builds the preset mapping
   with `engine::preset_patch` — the same source of truth as the CLI wizard —
   and returns the per-field diff, `restart_required` and warnings.

The CLI wizard (`ibis config fast`) mirrors the same steps in the terminal and
writes through the same engine patch. It also offers optional advanced editors
for HTTP endpoint leaf fields (auth, headers, dimensions, cost/origin, USD) and
agent policy fields (permissions, limits, delegation).

Both the onboarding **Apply** button and the Defaults preset buttons call
`POST /api/v1/settings/preset`; the SPA keeps no preset mapping of its own, so
the UI and `ibis config fast --preset` cannot drift.

### Wizard commands

| Command | Behavior |
|---|---|
| `ibis config` / `ibis config fast` | Probe, detection, preset, optional login, embedding choice, paths |
| `ibis config fast --preset local-first` | Non-interactive: apply the preset, no prompts |
| `ibis config fast --preset "free-first;embedding=ollama"` | Non-interactive with the Ollama embedding path |
| `ibis config fast --preset "byok;embedding=endpoint:embed-local;embedding_dimensions=1024"` | Non-interactive with a registered embedding endpoint |
| `ibis config full` | Fast plus DB, legacy embeddings, SMTP, ticketing, timeouts |
| `ibis config show` | Masked summary + `/settings` URL |
| `ibis config recommend` | JSON from the settings engine |

Non-interactive settings accept `embedding=keep|ollama|endpoint:<name>`,
`embedding_model=<name>` and `embedding_dimensions=<n>`. `--non-interactive`
requires `--preset`; CI runs never prompt.

### API and MCP

`GET /api/v1/settings` returns the legacy keys plus `endpoints`,
`agent_backends`, `onboarding`, `migration` and `diagnostics`. `POST /api/v1/settings`
accepts the legacy body or the patch sections `endpoints`, `agent_backends`,
`defaults`, `embedding` (endpoint/model/dimensions plus the legacy
`provider`/`url`/`auto_start`/`auto_update` fields) and `gemini_keys`
(`{keys: [{key, rpm, tpm, rpd, owner, allow_overage}]}`, a full replacement;
an empty or masked key preserves the stored secret by owner, then position).
`POST /api/v1/settings/preset` is the onboarding/Defaults action: it accepts
`{preset, embedding?, endpoints?}` for `local-first`, `free-first`,
`subscription-first`, `byok` or `custom`, builds the preset patch with
`engine::preset_patch`, merges the explicit embedding choice (which wins over
the preset's own endpoint upsert) and returns the same
`{ok, path, diff, restart_required, warnings}` shape. An unknown or missing
preset is a `400 invalid_preset` with the frozen error shape. Loopback actions
cover endpoint test/models, agent detect/test/models/usage, login
start/status/complete/cancel and migration. Errors use
`{error: {code, field, message, action}, errors: [...]}`.

`UsageView` and `LoginFlowView` carry the additive `login_mode`
(`device_code|browser|api_key|none`, empty when the vendor does not report it);
legacy payloads decode with the empty default.

MCP tools keep their names: `settings_get` includes the new sections,
`settings_apply` accepts the endpoint/agent/defaults/embedding sections
(legacy fields are translated), `settings_open_ui` is unchanged. The Gemini
key pool (`gemini_keys`) is edited through the HTTP settings API and the SPA;
the MCP tool surface is unchanged.

#### Parameter coverage (WQ-8)

| Parameter | Wizard | Settings UI | API |
|---|---|---|---|
| `ai.endpoints.*` kind/base_url/auth/auth_name/api_key/api_key_env/headers/models/dimensions/cost/origin/usd/backend | Advanced endpoint editor | Providers form | `endpoints.upsert/remove` |
| Endpoint Gemini `keys[]` | — (single `gemini_key`) | Gemini multi-key editor | `endpoints.*.keys` / `gemini_keys` |
| `ai.agent_backends.*` enabled/binary/url/auto_start/permissions/limits/delegation/models | Advanced agent editor | Agents form | `agent_backends.upsert` |
| `ai.reasoning.provider` + `routing.cloud_fallback_order` | Preset / fast setup | Defaults + presets | `defaults` / `preset` |
| `ai.embedding.endpoint/model/dimensions` | Preset spec + endpoint editor | Embeddings | `embedding` / `preset` |
| `ai.embedding.provider/url/auto_start/auto_update` | `config full` (dimensions via endpoint editor/spec) | Embeddings legacy block | `embedding` |
| Gemini pool rpm/tpm/rpd/owner/allow_overage | — | Embeddings key rows | `gemini_keys` |
| `login_mode` (usage/login view) | — (output only) | Agents card / login flow | agent usage + login actions |

## Hot reload and restart cases

`AppState.ai` is a swappable cell (`Arc<RwLock<Arc<Client>>>`, like
`state.search`). Applying endpoint/agent/default/embedding changes calls
`rebuild_ai`, rebuilds the search adapter and returns
`restart_required=false`. A failed reload is reported honestly: the config is
saved, a warning is returned and `restart_required` becomes true.

A process restart is still required only for structural changes:
`runtime_mode`, `mode`, `port`, `db_url`, `db_namespace`, `db_database`,
`db_data_path`. The SPA shows the reason in the save response. The WQ-10
topology block (`db.*`, `runtime.*`) and the additive WQ-11 log-ingestion keys
are also boot-time config: they are read at load and a change needs a restart
(they are inert at their defaults today).

Residual restart cases and known limitations:

- The **Gemini multi-key pool** now sends `outputDimensionality` when a
  non-768 dimension is configured (the 768 default omits it, preserving the
  legacy wire body). The pinned default model `text-embedding-004` is retired
  upstream (404); set `ai.embedding.model` or the endpoint's `models.embed` to
  `gemini-embedding-001` to use the pool. Switching the built-in default is an
  owner decision (it changes the default wire body for a 3072-native model).
- The **eval seed** (`ibis-optimization::eval::seed_golden_estate`) reads the
  store's recorded dimension (`system:embedding`) and falls back to the default
  768 for a greenfield eval DB; `--dimensions` overrides it. An explicit
  `--dimensions` that disagrees with the store is rejected before any DDL
  (WQ-8 R3).
- The **opencode server is per call** (S5/S6 residual): pooling is a follow-up;
  latency includes the launcher start.
- The SPA **cannot clear an inline endpoint secret or headers by design**: an
  empty field keeps the stored value. Remove and re-add the endpoint to drop
  the secret. The Gemini key editor follows the same rule: a blank key on a
  stored row keeps it; deleting the row removes the key.
- The SPA's **Ollama embedding choice uses a registry endpoint** (creating
  `ollama-local` when needed). The legacy `ai.embedding.provider|url|
  auto_start|auto_update` fields are editable in the Embeddings screen's legacy
  block and are used only when `ai.embedding.endpoint` is empty; the wizard's
  `config full` path still writes the legacy provider directly.
- **Model pickers are best-effort** (the endpoint/agent may not expose a
  catalog); the text field remains authoritative.
- **Preset model defaults are editable guesses**; they are not downloaded or
  validated against the vendor catalog.
- **Agent detection runs per GET** (no cache); a slow CLI can delay the page.
- A **late DB bind** leaves the store dimension unknown until the next boot.
- **Agent reasoning** uses strict, single-turn, zero-tool profiles; muse/pi are
  excluded (documented above), and the opencode free tier requires a signed-in
  opencode account.

## Costs and quota (WQ-8)

- Endpoints carry `cost: free | subscription | paid` and `origin:
  local | cloud`, plus optional `usd_per_mtok_in` / `usd_per_mtok_out`. The
  Settings UI/API expose them and the presets set `cost`/`origin`.
- **Billing (WQ-8 R1):** the call sites pass the provider's `CostHint` to
  `CostTracker::record_usage_with_hint`. `free`/`subscription` endpoints record
  **$0 API cost** (tokens are still counted for quota/observability); `paid`
  endpoints bill `usd_per_mtok_in`/`usd_per_mtok_out` per side; a `paid`
  endpoint without prices — and any provider with no hint — keeps the blended
  $0.15/1M rate. The D13 cached-token discount applies to the prompt side in
  every mode. Composite reasoning stacks (hybrid router, fallback chain, cloud
  pool, D12 response cache) return no hint because the serving step varies per
  call, so they keep the blended rate; a directly selected endpoint provider
  bills its own pricing.
- The fallback order is always explicit (`routing.cloud_fallback_order`); the
  wizard presets write it. There is no hidden preference.
- Agent usage/quota is shown where the vendor exposes it (Codex limits, pi
  per-turn usage, Claude plan); no estimates are invented. `GET
  /api/v1/settings/agents/{key}/usage` returns `null` when the vendor does not
  expose it.

## Permissions and approvals (WQ-8)

- Reasoning through an agent runs a strict profile: one turn, text only, no
  tools, controlled system prompt, timeout.
- Delegated runs (`agent_run`, the 59th MCP tool) are E16 tasks with a
  checkpoint (`backend`, `session_id`, `turn`), events on `ibis://tasks`,
  abort/cancel, a turn/time budget and the backend's permission policy.
- `ask` parks a request in the loopback Approvals queue (settings screen/API);
  a timeout denies. The queue is never exposed to remote peers.
- `pi` is rejected unless `sandbox=true`; `deny_all`/`read_only` reject before
  any tool action.

## Legacy migration

`normalize_ai_config` runs in memory after the AI environment block and is
idempotent:

| Legacy | Migrates to |
|---|---|
| `ai.reasoning.clouds.gemini.keys` (+ root `gemini_keys`) | `gemini` endpoint (kind `gemini`, keys) |
| `ai.reasoning.clouds.openai_compat` | `openai_compat` endpoint (kind `openai_chat`) |
| `ai.reasoning.clouds.claude` | `claude` endpoint (kind `anthropic_messages`) |
| `ai.embedding.provider=gemini` | `ai.embedding.endpoint="gemini"`, 768 dims |
| `ai.embedding.provider=ollama` | legacy path unchanged (endpoint stays empty) |
| env `GEMINI_*` / `OPENAI_*` / `ANTHROPIC_*` / `EMBEDDING_*` | fills empty fields only |

The Settings Migration screen previews the diff and applies it with one click;
legacy fields stay readable afterwards. Wizard and Settings write only the new
format.

## Config sketch
```json
{
  "ai": {
    "endpoints": {
      "together": {
        "kind": "openai_chat",
        "base_url": "https://api.together.xyz/v1",
        "api_key_env": "TOGETHER_API_KEY",
        "models": { "chat": "deepseek-ai/DeepSeek-V4.1-Flash" },
        "cost": "paid",
        "origin": "cloud"
      }
    },
    "agent_backends": {
      "opencode": {
        "enabled": true,
        "binary": "opencode",
        "auto_start": true,
        "permissions": { "reasoning": "deny_all", "delegation": "ask" },
        "limits": { "max_concurrent_sessions": 2, "timeout_secs": 180 },
        "delegation": { "enabled": false, "max_turns": 40, "timeout_secs": 3600 }
      }
    },
    "embedding": {
      "provider": "ollama",
      "model": "nomic-embed-text",
      "url": "http://127.0.0.1:11434",
      "auto_start": true,
      "auto_update": true,
      "disk_cache": false,
      "disk_cache_ttl_secs": 2592000,
      "endpoint": "",
      "dimensions": 768
    },
    "reasoning": {
      "provider": "hybrid",
      "model": "auto",
      "context_only_fallback": true,
      "clouds": {
        "gemini": { "keys": [{ "key": "", "rpm": 100, "owner": "default" }] },
        "openai_compat": {
          "base_url": "https://api.openai.com/v1",
          "api_key": "",
          "model": "gpt-4.1"
        },
        "claude": { "api_key": "", "model": "claude-sonnet-4" }
      },
      "routing": {
        "mode": "auto",
        "local_provider": "ollama",
        "cloud_provider": "auto",
        "cloud_fallback_order": ["gemini", "openai_compat", "claude"],
        "use_cloud_when_no_gpu": true,
        "local_timeout_ms": 120000
      },
      "model_overrides": {
        "S": "granite4.1:3b",
        "M": "qwen2.5-coder:7b",
        "L": "gemma4:12b",
        "XL": "muse-glimmer"
      }
    },
    "response_cache": {
      "enabled": false,
      "ttl_secs": 604800
    },
    "observations": {
      "enabled": false,
      "min_cluster_size": 2,
      "max_members": 12,
      "hub_degree_max": 10,
      "max_clusters_per_repo": 25,
      "max_members_examined": 500,
      "max_scopes_per_project": 8,
      "max_llm_summaries_per_pass": 10,
      "families": ["fix_root_cause", "issue", "symbol", "file"],
      "decide_shadow": false
    }
  },
  "search": {
    "agentic": {
      "max_steps": 5,
      "token_budget": 120000,
      "max_repeated_searches": 2,
      "completion_check": "warn",
      "completion_min_coverage": 0.6
    }
  }
}
```

Legacy `ai.reasoning.keys` / top-level `gemini_keys` migrate into `clouds.gemini.keys` on load.

### `reasoning.provider`

| Value | Behavior |
|-------|----------|
| `hybrid` | Local Ollama + cloud pool (default outside plugin mode) |
| *endpoint name* | That `ai.endpoints` entry (HTTP or agent kind) |
| `ide_sampling` / `mcp_sampling` | Reasoning via MCP `sampling/createMessage` on the client session, fallback chain `sampling → lm_bridge → ollama` (default in plugin runtime mode) |
| `ollama` | Local only (legacy path) |
| `gemini` / `openai_compat` / `claude` / `cursor` | That provider only (legacy paths; after migration also endpoint names) |
| `none` | Context-only (no GenerateContent) |

Endpoint names win over built-ins. An unknown name warns and disables
reasoning; it never panics.

The `ide_sampling` chain skips legs that are not functional: no attached
sampling-capable MCP client (background work, clients without the
`capability.sampling` declaration) moves on to the LM bridge
(`IBIS_LM_BRIDGE_URL`, deprecated but still working), then to local
Ollama. With `context_only_fallback` on, an all-legs-failed request
degrades to the context-only pack instead of erroring.

## Code map

| Crate / module | Role |
|----------------|------|
| `crates/ibis-settings/src/engine.rs` | Probe, Recommend, Apply, the endpoint/agent views, `ApplyPatch` validation, presets, detection |
| `crates/ibis-settings/src/http.rs` | `/api/v1/settings` GET/POST, loopback actions (test/models/login/usage/migrate) |
| `crates/ibis-settings/src/ephemeral.rs` | Plugin-mode loopback settings server |
| `crates/ibis-settings/assets/web` | Embedded SPA (no build step): onboarding, Providers, Agents, Embeddings, Defaults, Migration, Diagnostics, Approvals, Memory |
| `crates/ibis-wizard` | CLI `config fast` / `full`, presets, detection, optional login, embedding choice |
| `crates/ibis-agents` | Six vendor adapters, `AgentRegistry`, detection/auth/login/usage, `AgentReasoningProvider`, sessions |
| `crates/ibis-ai/src/http_endpoint.rs` | `HttpEndpointProvider` + the five HTTP dialects (OpenAI chat/embed, Anthropic, Gemini, Ollama) |
| `crates/ibis-ai/src/ollama_chat.rs` | Local `/api/chat` |
| `crates/ibis-ai/src/openai_compat.rs` | OpenAI-compatible chat (legacy wrapper) |
| `crates/ibis-ai/src/claude.rs` | Anthropic Messages API (legacy wrapper) |
| `crates/ibis-ai/src/cloud_pool.rs` | Multi-cloud failover |
| `crates/ibis-ai/src/router.rs` | Hybrid ReasoningRouter |
| `crates/ibis-core/src/config.rs` | Config schema, endpoint/agent types, validation, `normalize_ai_config` |
| `crates/ibis-core/src/reasoning.rs` | Normalize + cloud helpers, migration constants |
| `crates/ibis-server/src/assembly.rs` | `assemble_ai`: registry → providers, agent reasoning, embedding dimensions |
| `crates/ibis-server/src/state.rs` | Hot-swappable `AppState.ai`, `rebuild_ai` |
| `crates/ibis-server/src/approvals.rs` | Loopback approvals queue for delegated runs |
| `crates/ibis-server/src/agent_run.rs` | E16 `agent_run` task: parameters, permission policy, checkpoint, events, budget |

## Related history

- Embedding/reasoning interfaces: [ai_generalization_proposal.md](ai_generalization_proposal.md) (superseded for hybrid/multi-cloud by this guide)
- Original wizard proposal: [cli_and_wizard_proposal.md](cli_and_wizard_proposal.md) (`fast`/`full` replace Fast/Detailed naming)
- Runtime modes / plugin: [runtime_modes.md](runtime_modes.md)
- Typed memory layer: [memory_layer.md](memory_layer.md)
- Changelog: [changelog_20260919.md](changelog_20260919.md), [changelog_20261009.md](changelog_20261009.md)
