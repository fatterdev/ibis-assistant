# IDE host, shared runtime, and IDE-provided models

**Date:** 2026-09-20  
**Status:** Implemented across stacked PRs (ephemeral Settings, Cursor plugin surface, `ide-host`, LM bridge, VS Code extension)  

> **F0.5 update (2026-10-29):** the IDE-provided-models reasoning primary is
> now MCP sampling (`sampling/createMessage` over the MCP session); the LM
> bridge is deprecated and only serves as chain fallback
> (`sampling → lm_bridge → ollama`, `IBIS_LM_BRIDGE_*`).

## Summary

Ibis does **not** load the runtime in-process into Cursor or VS Code (no FFI / shared-library host). A thin Node **ide-host** optionally sits between the IDE and the `ibis` binary:

- **Default:** each IDE spawns its own `ibis -mode stdio -runtime-mode plugin` child.
- **Shared runtime (optional):** both IDEs attach to one **personal** HTTP daemon via `IBIS_MCP_URL=http://127.0.0.1:3030/mcp`.
- **IDE-provided LLM:** primary via is now **MCP sampling** (`sampling/createMessage` on the MCP session — F0.5, default `ai.reasoning.provider=ide_sampling` in plugin mode). The loopback LM bridge (`IBIS_LM_BRIDGE_URL`, default `http://127.0.0.1:39201`) is **deprecated but still working**: it remains only as the middle fallback of the `sampling → lm_bridge → ollama` chain.

## Architecture

```mermaid
flowchart TB
  Cursor[Cursor plugin]
  VSCode[VS Code extension]
  Host[ide-host]
  Personal[Personal daemon :3030]
  ChildA[stdio child A]
  ChildB[stdio child B]
  Bridge[LM bridge :39201]
  Cursor -->|default| ChildA
  VSCode -->|default| ChildB
  Cursor -->|IBIS_MCP_URL| Personal
  VSCode -->|IBIS_MCP_URL| Personal
  Host --> Bridge
  ChildA --> Bridge
  Personal --> Bridge
```

## Runtime uniqueness

| Scenario | Unique process / DB? | Notes |
|----------|----------------------|-------|
| Cursor only, default `mcp.json` | Yes (one child) | Plugin data dir |
| Cursor + VS Code, both default spawn | **No** | Two children; **never** share one SurrealDB silently |
| Both set `IBIS_MCP_URL` → personal `/mcp` | **Yes** | Preferred shared path |
| One owns stdio, other uses host-exported HTTP MCP | Stretch / future | Documented only |

Env:

| Variable | Meaning |
|----------|---------|
| `IBIS_MCP_URL` | When set, ide-host attaches to Streamable HTTP MCP instead of spawning |
| `IBIS_DATA_DIR` | Plugin data dir (isolated spawn only) |
| `IBIS_LM_BRIDGE_URL` | `ibis` host LM RPC (default `http://127.0.0.1:39201`) |
| `IBIS_BIN` | Override `ibis` executable for spawn |

## Daemon discovery for the plugin fallback

An isolated stdio child (the default spawn path) only runs its bounded
consolidation fallback when no daemon answers. WQ-12 F3 probes, in order:

1. `IBIS_MCP_URL`, when it is a loopback endpoint (`http`/`https`, IP literal
   or `localhost`; default ports 80/443; userinfo/path ignored).
2. `cfg.port` — the port this runtime would attach to (default 3030).
3. The documented fallbacks **3030** and **3031** (the same pair the Settings
   probe uses).

Remote attach URLs and hostnames are ignored on purpose: discovery never does
DNS or network I/O outside loopback, and a remote daemon does not own the
child's local store. Each dial has a 250 ms budget and the whole walk a 500 ms
deadline, so the capture response is never delayed (the gate runs inside the
spawned task anyway). The probe is a TCP dial, not an HTTP handshake: a
non-Ibis listener is a **safe false positive** that only makes the child skip
its one-shot pass — it never blocks capture, never corrupts data and never
runs two passes.
The matched source is logged at debug level (`IBIS_MCP_URL` / `cfg.port` /
`fallback-port`), never the URL or credentials.

## Settings UI

- Personal: `http://127.0.0.1:<port>/settings/`
- Plugin stdio: `settings_open_ui` reuses personal when reachable, else **ephemeral** loopback + `?token=`
- Toggle: **Use IDE-provided models when available** → `ai.reasoning.use_ide_provided_models`
- Memory browser + optional **Write memories to `.ibis/memory/*.md`** (`memory.projection_enabled`, default off). SurrealDB remains source of truth. Operator guide: [memory_layer.md](memory_layer.md).

## Shared memory with two IDEs

Typed memory (`memory_*`, `load_session_context`, `capture_observation`, …) is stored in whichever SurrealDB the attached runtime owns.

- **Recommended:** personal HTTP daemon + `IBIS_MCP_URL` so Cursor and VS Code share one memory table (and one consolidation backlog).
- **Isolated plugin children:** each IDE has its own DB; use `memory_export` / `memory_import` to transfer, or promote durable notes via `memory_share` after import.
- Actor attribution: HTTP header `X-Ibis-Actor` or tool arg `actor` (stdio/plugin). Since F4-A5 the ide-host attach path sends the header on every request from the VSIX `ibis.identity.actor` setting or the `IBIS_ACTOR` environment variable (the http stdio bridge forwards `IBIS_ACTOR` too); the runtime trusts the header from loopback peers only.

## Packages

| Path | Role |
|------|------|
| [`cursor-plugin/`](../cursor-plugin/) | Cursor: MCP, commands, rules, skill, hook, STATUS |
| [`ide-host/`](../ide-host/) | Shared spawn / attach / LM RPC |
| [`vscode-extension/`](../vscode-extension/) | VS Code packaging |
| [`crates/ibis-ai/src/cursor_lm.rs`](../crates/ibis-ai/src/cursor_lm.rs) | LM bridge client (Rust) |

## Explicitly rejected / later

| Item | Status |
|------|--------|
| Native in-process bridge (FFI) | Rejected |
| Marketplace / Open VSX publish CI | Later (local VSIX first) |
| Native IDE Settings webview | Later (browser ephemeral enough) |
| OAuth MCP | Unchanged out of scope |

## Related

- [runtime_modes.md](runtime_modes.md)
- [ai_and_settings.md](ai_and_settings.md)
- [cursor-plugin/STATUS.md](../cursor-plugin/STATUS.md)
