# Nightly live eval (WQ-12 F10)

The live memory-extraction gate is stochastic (the extractor runs at
`temperature: 0.1`) and needs the local Strix model plus a SurrealDB sidecar.
It is therefore a **local scheduled job**, not a GitHub Actions runner: the
repository default CI stays the deterministic replay gate.

## What runs

| Step | Command | Needs |
|---|---|---|
| Replay gate | `ibis eval memory-capture --provider replay` | nothing (committed responses) |
| Live gate | `ibis eval memory-capture --provider openai_compat --url http://127.0.0.1:8080/v1 --model qwen3.8-27b --repeat 3` | `StrixServer` on `:8080` |
| Retrieval | `ibis eval retrieval --embedder offline --min-recall-5 0.75` | SurrealDB on `:38000` |
| Observations | `ibis eval observations` | SurrealDB on `:38000` |

The live gate uses `--repeat 3` and the median aggregation from WQ-12 F1: one
stochastic red run does not fail the gate; a systematically red run still does.
The retrieval/observations steps run in a per-run database
(`nightly_<timestamp>`) so they never contaminate a shared store.

## Prerequisites

- `ibis.exe` (default `target\release\ibis.exe`, then
  `target\debug\ibis.exe`; override with `-IbisBin`).
- `surreal.exe` (default `IBIS_SURREAL_BIN` / `SURREAL_BIN`, then
  `target\release\surreal.exe` / `target\debug\surreal.exe`; override with
  `-SurrealBin`). Skip the DB steps with `-SkipDbEval`.
- `StrixServer` running on `127.0.0.1:8080` for the live gate. It is a
  **manual** Windows service; the job checks it and fails with an actionable
  message, it never calls `Start-Service`. `StrixEmbed` is not needed by these
  evals. Skip the live step with `-SkipLive`.
- SurrealDB is started and stopped by the job when it is not already running on
  `:38000`. `-KeepDb` leaves it alive for inspection.

## Register the task

Current-user Task Scheduler job (no elevation), daily at 03:30:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\register-nightly-live-eval.ps1 -At 03:30
```

The task runs `wscript.exe //B //Nologo scripts\nightly-live-eval.vbs`, which
launches PowerShell hidden (no console flash). Remove it with:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\register-nightly-live-eval.ps1 -Unregister
```

Run it immediately:

```powershell
Start-ScheduledTask -TaskName "Ibis Nightly Live Eval"
```

## Manual runs

```powershell
# Full gate: replay + live (3 runs) + SurrealDB evals.
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\nightly-live-eval.ps1 -Repeat 3

# Deterministic replay only (no Strix, no SurrealDB).
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\nightly-live-eval.ps1 -SkipLive -SkipDbEval

# Check binaries and ports without running an eval.
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\nightly-live-eval.ps1 -PreflightOnly
```

Useful switches: `-Model`, `-ProviderUrl`, `-OutRoot`, `-SurrealData`,
`-KeepDb`, `-RetentionDays` (default 30, `0` keeps everything), `-Quiet`.

## Outputs and failure behavior

Each run writes under `artifacts/eval/nightly/<yyyyMMdd-HHmmss>/` (gitignored):

- `summary.json` — status, exit code, step table, model, repeat, binary paths;
- `memory-capture-replay.json`, `memory-capture-live.json`;
- `retrieval-offline.json`, `observations.json`;
- `nightly.log` and one `<step>.log` per eval.

Exit codes: `0` pass, `1` an eval failed, `2` preflight/startup error. The
scheduled task records the same result in Task Scheduler history.

Optional issue creation: set `IBIS_NIGHTLY_GH_ISSUE=1` in the task environment
and have `gh` authenticated; a failed run creates one GitHub issue with the
summary and the log tail. It is off by default (no issue spam).

## CI and security

- `.github/workflows/ci.yml` is unchanged: the `retrieval-eval` job keeps the
  replay memory-capture gate and the hosted SurrealDB sidecar; the live model
  gate is not exposed to pull requests.
- No self-hosted runner, no inbound port, no repository secret. The job talks
  to `127.0.0.1` only; the live provider key is the local placeholder
  `local`.
- `artifacts/` is gitignored; reports never contain raw transcripts or
  secrets (the capture pipeline redacts before the eval).

## Limits

- The task runs only while the machine is on and the user is logged in;
  `-StartWhenAvailable` catches up after a missed start.
- The live gate is stochastic by design; use `--repeat 3` and the median
  aggregate. A single red run is a signal to rerun, not a regression unless it
  repeats.
- The Strix services remain manual by policy; the job never elevates or starts
  them.
