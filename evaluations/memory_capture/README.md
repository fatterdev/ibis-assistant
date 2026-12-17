# Memory-capture evaluation (WQ-12)

Golden dataset for `ibis eval memory-capture` (T2.1). T0.1 pinned the **shape**
and three seed cases; T2.1 expands it to 10–20 cases and wires the runner/CI
gate. The dataset is intentionally small and deterministic: every expected
memory is justified by an event in the transcript, and the secret cases must
produce zero leakage.

## Files

```text
evaluations/memory_capture/
  README.md          this contract
  cases.yaml         case index + expectations
  cases/*.jsonl      synthetic canonical transcripts (one event per line)
  replay/*.json      committed model responses for the CI-safe replay run
  <harness>/         native harness fixtures (T0.3 readers)
```

Real harness fixtures (Cursor/Copilot/Claude Code/OpenCode native shapes) live
under `evaluations/memory_capture/<harness>/`. `cases/*.jsonl` uses the
canonical event shape below so the extraction eval does not depend on a
harness version.

## `cases.yaml`

```yaml
version: "1"
rubric: memory_capture.v1
cases:
  - id: c01_rule_explicit
    transcript: cases/c01_rule_explicit.jsonl
    expect:
      memories:
        - kind: rule
          status: current          # evidence: explicit user statement
          title_contains: "never retry"
      noise_max: 0
      secrets: 0
      proposed_max: 0
```

- `kind` is one of `decision`, `fix`, `rule`, `constraint`, `gotcha`.
- `status` is `current` (evidence-backed) or `proposed` (`details.review=pending`).
- `title_contains` is a case-insensitive substring, not an exact title: the
  extractor may phrase the title differently.
- `noise_max` bounds extra memories that are not listed in `expect.memories`.
- `secrets` must be `0` for every case; the runner also scans the stored
  content for the raw secret strings from the fixture.
- `proposed_max` bounds how many expected-current memories may fall back to
  `proposed`; it defaults to `0` for evidence-backed kinds.
- `candidates` (optional) seeds the duplicate window the extractor sees, so a
  `merge`/`supersede` case can be evaluated without a live store.
- `action` (optional, per expected memory) pins `create|merge|supersede`; it is
  not required for a create.
- `title_contains_any` (optional) accepts additional title substrings (e.g. the
  same rule in another language); it is OR-ed with `title_contains`.
- `kinds` (optional, per expected memory) accepts additional kinds when the
  information is genuinely ambiguous; the primary `kind` still drives the
  per-kind metrics.
- `personal: true` (optional, per case) runs the extractor with the
  `local_only:M` route hint and is reported as `route_hint` in the case result.

## Running the eval

```sh
# CI-safe: committed model responses, no provider needed.
ibis eval memory-capture --dataset evaluations/memory_capture/cases.yaml \
  --provider replay

# Live quality gate (any OpenAI-compatible chat endpoint).
ibis eval memory-capture --dataset evaluations/memory_capture/cases.yaml \
  --provider openai_compat --url https://api.deepinfra.com/v1/openai \
  --model deepseek-ai/DeepSeek-V4.1-Flash-1017 --api-key "$OPENAI_API_KEY" \
  --out artifacts/eval/memory-capture.json
```

The replay responses live in `replay/<case-id>.json`. They are the parser and
scoring contract, not a quality claim: the quality gate is the live run, whose
report records the provider/model and the precision/recall/noise/secret/token
numbers.

## Canonical transcript (`cases/*.jsonl`)

One JSON object per line, UTF-8, no trailing metadata:

```json
{"type":"session","session_id":"c01_rule_explicit","harness":"synthetic","project":"ibis"}
{"type":"user","text":"From now on, never retry a write after a transaction conflict more than 3 times."}
{"type":"assistant","text":"Understood; I will treat that as a project rule."}
{"type":"tool","name":"edit_file","input":{"path":"crates/ibis-db/src/exec.rs"},"output":{"ok":true}}
{"type":"end","completed":true}
```

`type` is `session` | `user` | `assistant` | `tool` | `end`. The synthetic
reader maps `tool` events to canonical signals (`file_edit`, `test_run`,
`build`, `commit`, `pr`, `config_change`, `dependency_change`,
`schema_migration`, `user_correction`, `explicit_intent`). A transcript
without an `end` event is treated as aborted (`completed=false`).

## Native harness fixtures (`<harness>/`)

These files pin the shapes the Rust readers accept (WQ-12 T0.3). They are
**synthetic**: no real user session, no credential.

| Harness | Fixture | Shape |
|---|---|---|
| Cursor | `cursor/stop.jsonl` | JSONL `{"role","message":{"content":[{"type":"text"|"tool_use",…}]}}`; control records such as `turn_ended` are ignored. The first user message carries the start in a `<timestamp>…</timestamp>` tag. |
| Cursor | `cursor/stop_timestamped.jsonl` | The same shape with a per-event top-level `timestamp` (newer transcript versions). |
| Copilot CLI | `copilot/events.jsonl` | JSONL dotted events: `session.start`, `user.message`, `assistant.message` (`toolRequests[]`), `tool.execution_complete` (`toolTelemetry.properties.filePaths`); every event carries a top-level `timestamp`. |
| Claude Code | `claude-code/transcript.jsonl` | JSONL `{"type":"user|assistant","message":{…},"sessionId","isSidechain"}` with `text`/`tool_use`/`tool_result` blocks; `isSidechain:true` is skipped. Every event carries a top-level `timestamp`. |
| OpenCode | `opencode/session.json` | The `opencode export <id>` document: `{info, messages:[{info, parts:[{type:"text"|"tool",…}]}]}`. |
| OpenCode | `opencode/session_timed.json` | The same export with the real `info.time.created` fields (epoch milliseconds) on the session and on each message. |

### First-event timestamp (F4)

`first_event_timestamp(raw, harness)` in `crates/ibis-search/src/memory/harness.rs`
extracts the **session start** from the first timestamped event so the first
capture can attribute a commit made before the first stop:

- Cursor: the `<timestamp>…</timestamp>` tag on the first user message (the
  `(UTC±h)` suffix is honored), or the first per-event `timestamp`;
- Copilot CLI / Claude Code: the first top-level `timestamp`;
- OpenCode: `info.time.created` (epoch milliseconds; seconds are accepted
  too), else the first message's `info.time.created`;
- canonical/synthetic JSONL: a `timestamp`/`created_at`/`ts` field when one is
  injected.

Parsing stops at the first timestamped event, never errors, and returns `None`
when the shape has no timestamp. The CLI then falls back to the transcript
file mtime; with neither, the capture stays transcript-only (fail open).

The readers never trust a field name alone: a tool that writes a file or runs a
command is classified semantically by the existing canonical signal mapper
(`edit`/`write`/`patch` → `file_edit`, `test` → `test_run`, `bash`/`shell` →
`shell_command`, …), so a new harness tool name still lands in the right bucket.

**Fail open:** if a fixture is malformed or a harness changes shape, the reader
returns the bounded raw transcript tail (`fallback=true`) instead of failing
the capture. The digest is redacted and capped by `memory.capture.*` as usual.

Source of the shapes (verified 2026-11-20):

- Cursor hooks reference: `transcript_path` on the `stop` payload; CLI
  transcripts are JSONL under `~/.cursor/projects/<project>/agent-transcripts/`.
- GitHub Copilot hooks reference: `agentStop` carries `transcriptPath`; the
  CLI writes `~/.copilot/session-state/<sessionId>/events.jsonl`.
- Claude Code hooks reference: `Stop` carries `transcript_path`; the JSONL
  transcript uses the `parentUuid`/`isSidechain` envelope.
- OpenCode SDK: `session.messages()` returns `{info, parts}` records; the
  `opencode export` command serializes them as one JSON document.

## Metrics and gates (T2.1)

| Metric | Gate |
|--------|------|
| Precision `rule` / `constraint` | ≥ 0.85 |
| Precision `decision` / `fix` | ≥ 0.80 |
| Noise rate | ≤ 0.15 |
| Secret leakage | 0 |
| Token budget per session | within `memory.capture.max_delta_chars` / `max_turns` |
| Duplicate rate | 0 rows for a replayed `capture_hash` |

A kind below its gate stays `proposed` until the extractor improves; the
runner reports per-kind precision/recall, duplicate rate, noise rate, secret
leakage and tokens/session.
