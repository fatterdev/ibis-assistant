# Ibis Assistant — Claude Code plugin

One hook, one line: on `Stop`, Claude Code sends its hook payload (including
`transcript_path` and `session_id`) to `ibis hook claude-code`. The Rust reader
normalizes the Claude Code JSONL transcript, redacts secrets, and stores a
bounded digest through `capture_session_delta`.

## Install

1. Build/install the `ibis` binary so it is on `PATH`.
2. Add this directory as a local plugin in Claude Code (plugin marketplace or
   `--plugin-dir`), or copy `hooks/hooks.json` into your project settings.
3. Start the Ibis daemon (recommended) or use the plugin-only stdio runtime.

## What it does not do

- No transcript archive: only the bounded, redacted digest is stored.
- No JS logic in the hook: `ibis hook claude-code` reads stdin, maps the
  harness fields, and fails open with `{}` when no transcript is available.
- No automatic `current` memory here: extraction/promotion is the consolidation
  loop's job (`extract_session_delta`).
