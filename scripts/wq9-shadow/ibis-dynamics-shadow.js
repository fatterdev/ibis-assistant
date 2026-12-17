/**
 * WQ-9 T5.2/T5.3 — shadow-profile wrapper for the Ibis OpenCode plugin.
 *
 * This file is a ready-to-apply alternative to editing the user's global
 * environment. OpenCode loads it from `opencode.jsonc`; the wrapper pins the
 * Ibis CLI, the isolated shadow store and the shadow daemon endpoint, then
 * re-exports the real plugin unchanged.
 *
 * Why a wrapper:
 *  - the real plugin reads `IBIS_BIN` / `IBIS_DATA_DIR` / `IBIS_MCP_URL` from
 *    `process.env` at hook time, so setting them here is enough;
 *  - no user-level environment variable is changed and the normal (non-shadow)
 *    OpenCode profile is untouched;
 *  - a missing repo plugin or a broken path fails open: sessions keep working.
 *
 * Install (merge, do not replace the whole config):
 *   "plugin": [
 *     "C:\\Users\\fabio\\.local\\share\\opencode\\worktree\\936ebc\\wq9-t41\\scripts\\wq9-shadow\\ibis-dynamics-shadow.js"
 *   ]
 *
 * Do not install `ibis-capture.js` or a second `ibis-dynamics.js` next to this
 * wrapper: capture would run twice.
 */

import { pathToFileURL } from "node:url";

const SHADOW_ROOT =
  "C:\\Users\\fabio\\.local\\share\\opencode\\ibis-shadow-wq9";
const REPO_ROOT =
  "C:\\Users\\fabio\\.local\\share\\opencode\\worktree\\936ebc\\wq9-t41";
const REAL_PLUGIN = `${REPO_ROOT}\\opencode-plugin\\ibis-dynamics.js`;

// The CLI and the store. These values are read by the plugin-spawned `ibis`
// process; `IBIS_MCP_URL` wins over daemon/bridge discovery.
process.env.IBIS_BIN = `${SHADOW_ROOT}\\bin\\ibis.exe`;
process.env.IBIS_DATA_DIR = SHADOW_ROOT;
process.env.IBIS_MCP_URL = "http://127.0.0.1:3031/mcp";
// Keep the CLI out of a project-level config.json: plugin mode resolves
// `<IBIS_DATA_DIR>/config.json`, i.e. the shadow profile.
process.env.RUNTIME_MODE = "plugin";

// Recall/telemetry defaults. Override per session only if you know why.
process.env.IBIS_OPENCODE_RECALL = process.env.IBIS_OPENCODE_RECALL || "1";
process.env.IBIS_OPENCODE_RECALL_CHARS =
  process.env.IBIS_OPENCODE_RECALL_CHARS || "2400";
process.env.IBIS_OPENCODE_TELEMETRY = process.env.IBIS_OPENCODE_TELEMETRY || "1";
// Read-only auto-allow stays opt-in even in the shadow window.
process.env.IBIS_OPENCODE_AUTOALLOW_READONLY = "0";

let factory = async () => ({});
try {
  const real = await import(pathToFileURL(REAL_PLUGIN).href);
  if (typeof real.IbisDynamics === "function") {
    factory = real.IbisDynamics;
  }
} catch {
  // Fail open: a moved worktree must not break the agent session.
}

export const IbisDynamics = factory;
