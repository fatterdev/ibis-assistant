# Ibis dynamics - OpenCode V2 shadow plugin (WQ-9)

V2 port of `opencode-plugin/ibis-dynamics.js`. The plugin is a **directory**
(`package.json` + `index.js`) because OpenCode V2 rejects a configured `.js`
file with `configured plugin path must be a directory`.

It pins the isolated shadow profile and keeps the four fail-open behaviours of
the V1 plugin:

1. **Recall** - once per session, `ibis memory session --format text --limit 5
   --max-chars 2400 --workspace <session directory>` is injected into the
   model-visible system context.
2. **Telemetry** - one content-free JSONL record per Ibis tool call in
   `%LOCALAPPDATA%\ibis\opencode\events.jsonl` (`ts`, `sessionID`, `tool`,
   `args_hash`, `title`, `output_chars`; no args, output or content).
3. **Capture** - on `experimental.idle`, the transcript is sent to
   `ibis memory capture --harness opencode --transcript -`.
4. **Compaction** - a bounded continuity block (5 items / 1600 chars) is
   appended to the compaction request.

The optional read-only auto-allow is wired to `permission:evaluate` but stays
off in the shadow window (`IBIS_OPENCODE_AUTOALLOW_READONLY=0`). To opt in,
change that pin to `"1"` in the installed copy.

Every hook catches its own errors, never throws and never prints to stdout.
This plugin owns capture: do **not** also install `ibis-capture.js` or the V1
`ibis-dynamics.js`.

## Install (global config)

OpenCode V2 uses `plugins` (plural) and a directory path:

```jsonc
{
  "$schema": "https://opencode.ai/config.json",
  "plugins": [
    "C:\\Users\\fabio\\.local\\share\\opencode\\worktree\\936ebc\\wq9-t41\\scripts\\wq9-shadow\\plugin-v2"
  ]
}
```

Notes:

- The path above is the **main worktree** after cherry-pick. While testing the
  V2 port from the dedicated worktree, point at
  `...\worktree\936ebc\wq9-plugin-v2\scripts\wq9-shadow\plugin-v2` instead.
- Remove the V1 entry from `plugin` (singular), e.g.
  `...\wq9-shadow\ibis-dynamics-shadow.js`. V2 skips it with a warning:
  `configured plugin path must be a directory`.
- Do not add a second capture plugin.
- The plugin is a local directory, so there is nothing to `npm install`.
  `@opencode/plugin` is provided by the OpenCode host at runtime.

The config change needs a reload/restart, which the install manager performs.
This worktree does not touch the global `opencode.jsonc`.

## Rollback

1. Remove the `plugin-v2` entry from `plugins` in `opencode.jsonc` (or restore
   the previous config backup).
2. Reload/restart OpenCode.
3. Optional cleanup: delete `%LOCALAPPDATA%\ibis\opencode\events.jsonl` and the
   probe artifacts under `%TEMP%\opencode\wq9-plugin-v2-probe`.

The plugin stores no state of its own; removing it leaves sessions unaffected.

## Behaviour details

- **Environment pin** (module top, same as the V1 wrapper):
  `IBIS_BIN=<shadow>\bin\ibis.exe`, `IBIS_DATA_DIR=<shadow>`,
  `IBIS_MCP_URL=http://127.0.0.1:3031/mcp`, `RUNTIME_MODE=plugin`,
  `IBIS_OPENCODE_RECALL=1`, `IBIS_OPENCODE_RECALL_CHARS=2400`,
  `IBIS_OPENCODE_TELEMETRY=1`, `IBIS_OPENCODE_AUTOALLOW_READONLY=0`.
  `IBIS_OPENCODE_RECALL`, `IBIS_OPENCODE_RECALL_CHARS` and
  `IBIS_OPENCODE_TELEMETRY` keep a pre-existing value, exactly like the V1
  wrapper.
- **Workspace** - resolved per session from `ctx.session.get()` ->
  `location.directory`, then `ctx.location.directory`, then
  `ctx.location.project.directory`.
- **Recall once per session** - the session ID is recorded before the CLI runs,
  so a slow/broken CLI is not retried on every message. The record is cleared
  on `experimental.idle`, so a later turn can refresh the block.
- **Capture** - V2 `session.context()` messages are normalised to the V1
  `opencode export` document (`{ info, messages: [{ info, parts }] }`) that
  `ibis memory capture --harness opencode` parses. The child is unref'd; the
  hook does not wait for the CLI.
- **CLI runner** - asynchronous, 5 s timeout, 64 KB stdout cap, kill on timeout
  or overflow, empty result on any error.

## Verification

```powershell
node --check index.js
node --check smoke.mjs
node smoke.mjs
```

The smoke test stubs `@opencode/plugin`, captures the registered hooks, and
drives recall, telemetry, capture, compaction, permissions and CLI failure
against a fake `ibis` CLI.

A real 2.4.1 load check can be done with a scratch project and a private
server (no restart of the user's service):

```powershell
opencode-cli.exe --standalone api get /api/plugin   # from the scratch project
```

In 2.4.1 this endpoint returned an empty list for the scratch location even
while the plugin was active, so use the server log (`msg="loading plugin"`) or
a wrapper that records `setup()` and hook registration. Do not edit the global
config just to test.
