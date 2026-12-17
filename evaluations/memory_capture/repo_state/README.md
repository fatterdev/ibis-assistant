# Repo-state capture fixtures (WQ-12 T1.1)

These fixtures pin the harness-independent repo snapshot that the CLI injects
into a session transcript (or appends to a prebuilt digest) and that
`ibis-search` normalizes into `details.repo_state`.

| File | Pins |
|------|------|
| `repo_snapshot.json` | The flat, scalar-only snapshot shape: branch/head/base, `git status --porcelain` lines (`" M path"`, `"?? path"`), paths, commits and the bounded diffstat. |
| `session_with_repo.jsonl` | A canonical transcript with a `{"type":"repo"}` record: the digest renders `REPO: {json}`, `TOOL_CALLS: 1`, derives `dependency_change` from `Cargo.toml`, `file_create` from the untracked path and `commit` from the session commit. |
| `session_unknown_tool.jsonl` | An unknown tool name with a `command` input still classifies as `test_run`: the semantic normalizer reads behaviour, not a tool-name allowlist. |
| `session_non_git.jsonl` | A non-git workspace: `available=false`, `coverage=transcript_only`, and a reduced-coverage note. The transcript is still captured. |

The CLI writes the same state under `details.repo_state` (no new table) and
stores `details.capture_priority` (`fast`/`queued`) plus
`details.capture_signals`. In `hybrid`/`full` an unknown tool is still
captured (queued, never skipped); only `signals` mode uses the fast path as a
gate.
