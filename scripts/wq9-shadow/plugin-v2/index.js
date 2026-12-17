/**
 * Ibis Assistant - OpenCode V2 shadow plugin (WQ-9).
 *
 * Port of `opencode-plugin/ibis-dynamics.js` (V1) to the V2 plugin API. The
 * four fail-open parts are unchanged in behaviour:
 *
 *  1. `ctx.session.hook("context", ...)` injects a bounded team recall block
 *     into the model-visible system context once per session.
 *  2. `ctx.tool.hook("execute.after", ...)` appends a content-free JSONL
 *     record for Ibis tool calls to `%LOCALAPPDATA%\ibis\opencode\events.jsonl`.
 *  3. `ctx.session.hook("experimental.idle", ...)` captures the transcript
 *     through `ibis memory capture --harness opencode --transcript -`.
 *  4. `ctx.session.hook("compaction", ...)` appends a bounded continuity block.
 *
 * The optional `ctx.permission.hook("evaluate", ...)` auto-allows a small
 * read-only Ibis allowlist only when `IBIS_OPENCODE_AUTOALLOW_READONLY=1`.
 *
 * This plugin already captures on idie: install either it or
 * `ibis-capture.js`, not both.
 *
 * The plugin is plain ESM with no build step and no runtime dependency beyond
 * Node built-ins. It never prints to stdout and never throws out of a hook.
 */

import { Plugin } from "@opencode/plugin";
import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { appendFileSync, existsSync, mkdirSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { dirname, join } from "node:path";

// ---------------------------------------------------------------------------
// Shadow profile pinning (identical to the V1 wrapper).
//
// The real plugin read these from `process.env` at hook time; the wrapper set
// them before re-exporting it. The values below target the isolated shadow
// store and the shadow daemon, never the personal profile.
// ---------------------------------------------------------------------------

const SHADOW_ROOT = "C:\\Users\\fabio\\.local\\share\\opencode\\ibis-shadow-wq9";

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

const RECALL_LIMIT = 5;
const DEFAULT_RECALL_CHARS = 2400;
const MIN_RECALL_CHARS = 200;
const MAX_RECALL_CHARS = 8000;
const COMPACTION_LIMIT = 5;
const COMPACTION_CHARS = 1600;
const CLI_TIMEOUT_MS = 5000;
const MAX_CLI_OUTPUT_CHARS = 64 * 1024;
const TELEMETRY_TITLE_CHARS = 160;
const ARGS_HASH_CHARS = 16;

/** Read-only Ibis tools that are safe to auto-allow (never mutating). */
const READONLY_IBIS_TOOLS = new Set([
  "analyze_blast_radius",
  "ask_project",
  "get_rules",
  "load_session_context",
  "memory_expand",
  "memory_list",
  "memory_search",
  "memory_workstream_list",
  "why_changed",
]);

/** Default-on boolean env flag; `0`, `false`, `off`, `no` disable it. */
function envEnabled(name, fallback) {
  const raw = process.env[name];
  if (raw === undefined || raw === null || String(raw).trim() === "") {
    return fallback;
  }
  const value = String(raw).trim().toLowerCase();
  return !(value === "0" || value === "false" || value === "off" || value === "no");
}

/** Bounded integer env flag. */
function envInt(name, fallback, min, max) {
  const raw = process.env[name];
  if (raw === undefined || raw === null || String(raw).trim() === "") {
    return fallback;
  }
  const parsed = Number(String(raw).trim());
  if (!Number.isFinite(parsed)) {
    return fallback;
  }
  return Math.min(max, Math.max(min, Math.trunc(parsed)));
}

/** Cap by Unicode code points (never by bytes or UTF-16 units). */
function capChars(value, max) {
  const text = String(value || "");
  const chars = Array.from(text);
  if (chars.length <= max) {
    return text;
  }
  return chars.slice(0, max).join("");
}

/** Collapse whitespace so a telemetry title stays a single bounded line. */
function oneLine(value, max) {
  return capChars(String(value || "").replace(/\s+/g, " ").trim(), max);
}

/** `IBIS_BIN` (default `ibis`); tolerate a quoted path. */
function ibisBin() {
  let value = String(process.env.IBIS_BIN || "").trim();
  if (
    (value.startsWith('"') && value.endsWith('"')) ||
    (value.startsWith("'") && value.endsWith("'"))
  ) {
    value = value.slice(1, -1).trim();
  }
  return value || "ibis";
}

/** Quote one argument for a `cmd.exe` command line. */
function quoteCmdArg(value) {
  return `"${String(value).replace(/"/g, '""')}"`;
}

/**
 * Build the child-process invocation. On Windows a `.cmd`/`.bat` wrapper must
 * run through the shell; pass one pre-quoted command string (no args) so Node
 * does not concatenate unescaped arguments.
 */
function commandFor(bin, args) {
  if (process.platform === "win32" && /\.(cmd|bat)$/i.test(bin)) {
    return {
      file: [quoteCmdArg(bin), ...args.map(quoteCmdArg)].join(" "),
      args: [],
      shell: true,
    };
  }
  return { file: bin, args, shell: false };
}

function safeCwd(directory) {
  try {
    const value = typeof directory === "string" ? directory.trim() : "";
    return value && existsSync(value) ? value : undefined;
  } catch {
    return undefined;
  }
}

/**
 * Run a bounded, non-interactive CLI command asynchronously and return trimmed
 * stdout. Async matters: this runs inside the OpenCode server, so a slow CLI
 * must not block the event loop for other sessions.
 */
function runCli(bin, args, cwd, timeoutMs) {
  return new Promise((resolve) => {
    let settled = false;
    let stdout = "";
    let timer;

    function finish(value) {
      if (settled) {
        return;
      }
      settled = true;
      if (timer) {
        clearTimeout(timer);
      }
      resolve(value);
    }

    try {
      const command = commandFor(bin, args);
      const child = spawn(command.file, command.args, {
        cwd,
        stdio: ["ignore", "pipe", "ignore"],
        windowsHide: true,
        shell: command.shell,
      });
      if (child.stdout) {
        child.stdout.setEncoding("utf8");
        child.stdout.on("data", (chunk) => {
          if (settled) {
            return;
          }
          stdout += chunk;
          if (stdout.length > MAX_CLI_OUTPUT_CHARS) {
            stdout = "";
            try {
              child.kill();
            } catch {
              // Already gone.
            }
            finish("");
          }
        });
      }
      child.on("error", () => finish(""));
      child.on("close", (code) => {
        finish(code === 0 ? String(stdout).trim() : "");
      });
      timer = setTimeout(() => {
        try {
          child.kill();
        } catch {
          // Already gone.
        }
        finish("");
      }, timeoutMs);
    } catch {
      finish("");
    }
  });
}

/** Bounded team recall block for the system prompt. */
async function buildRecallBlock(directory, maxChars) {
  const args = [
    "memory",
    "session",
    "--format",
    "text",
    "--limit",
    String(RECALL_LIMIT),
    "--max-chars",
    String(maxChars),
  ];
  if (directory) {
    args.push("--workspace", directory);
  }
  const recall = await runCli(ibisBin(), args, directory, CLI_TIMEOUT_MS);
  if (!recall) {
    return "";
  }
  return capChars(`Ibis recall (team memory; bounded):\n${recall}`, maxChars);
}

/** Bounded continuity block for compaction. */
async function buildCompactionBlock(directory) {
  const args = [
    "memory",
    "session",
    "--format",
    "text",
    "--limit",
    String(COMPACTION_LIMIT),
    "--max-chars",
    String(COMPACTION_CHARS),
  ];
  if (directory) {
    args.push("--workspace", directory);
  }
  const recall = await runCli(ibisBin(), args, directory, CLI_TIMEOUT_MS);
  if (!recall) {
    return "";
  }
  return capChars(
    `Ibis context carried across compaction (team memory; bounded):\n${recall}`,
    COMPACTION_CHARS,
  );
}

/** Deterministic JSON for a stable args hash. */
function stableStringify(value) {
  if (value === undefined) {
    return "null";
  }
  if (value === null || typeof value !== "object") {
    const encoded = JSON.stringify(value);
    return encoded === undefined ? "null" : encoded;
  }
  if (Array.isArray(value)) {
    return `[${value.map(stableStringify).join(",")}]`;
  }
  const keys = Object.keys(value).sort();
  const fields = keys.map(
    (key) => `${JSON.stringify(key)}:${stableStringify(value[key])}`,
  );
  return `{${fields.join(",")}}`;
}

/** Content-free fingerprint of tool arguments. */
function hashArgs(args) {
  try {
    return createHash("sha256")
      .update(stableStringify(args))
      .digest("hex")
      .slice(0, ARGS_HASH_CHARS);
  } catch {
    return "";
  }
}

/** `%LOCALAPPDATA%\ibis\opencode\events.jsonl`, or a temp fallback. */
function telemetryPath() {
  const base = String(process.env.LOCALAPPDATA || "").trim();
  if (base) {
    return join(base, "ibis", "opencode", "events.jsonl");
  }
  // The plugin runs inside the OpenCode server, which does not export the
  // Windows `LOCALAPPDATA` variable; on Windows the profile directory is the
  // documented per-user data root, so use it before the temp fallback (a temp
  // file is invisible to the weekly review and to the sessions that follow).
  if (process.platform === "win32") {
    const profile = String(process.env.USERPROFILE || homedir() || "").trim();
    if (profile) {
      return join(profile, "AppData", "Local", "ibis", "opencode", "events.jsonl");
    }
  }
  return join(tmpdir(), "ibis", "opencode", "events.jsonl");
}

/** An Ibis MCP tool is named `ibis_*` (or otherwise carries `ibis`). */
function isIbisToolName(value) {
  const name = String(value || "").toLowerCase();
  return name.startsWith("ibis_") || name.includes("ibis");
}

/**
 * Bare Ibis MCP tool names (the registry's memory/code surface). A V2 host
 * reports MCP calls by this name and puts the server in `metadata.server`, so
 * the server check alone cannot tell an Ibis tool from a built-in like `read`.
 */
const IBIS_MCP_TOOLS = new Set([
  "agent_run",
  "analyze_blast_radius",
  "analyze_logs",
  "as_of_project",
  "ask_project",
  "capture_observation",
  "capture_session_delta",
  "find_dead_code",
  "get_rules",
  "get_working_state",
  "git_configure_credentials",
  "ingest_code",
  "ingest_design_note",
  "init_project",
  "knowledge_diff",
  "load_session_context",
  "memory_add",
  "memory_bootstrap_git_store",
  "memory_consolidate",
  "memory_delete",
  "memory_expand",
  "memory_export",
  "memory_history",
  "memory_import",
  "memory_insights",
  "memory_list",
  "memory_promote",
  "memory_rebuild_git_notes",
  "memory_review",
  "memory_search",
  "memory_share",
  "memory_update",
  "memory_workstream_list",
  "memory_workstreams",
  "optimize_knowledge",
  "provide_collaborative_memory",
  "recent_failures",
  "repo_pr_complete",
  "repo_pr_create",
  "save_reasoning_outcome",
  "set_working_state",
  "settings_apply",
  "settings_get",
  "settings_open_ui",
  "store_rule",
  "sync_local_patch",
  "update_project_status",
  "why_changed",
]);

/** A bare Ibis MCP tool name (`memory_search`, not a built-in like `read`). */
function isMcpToolName(value) {
  return IBIS_MCP_TOOLS.has(String(value || "").trim());
}

/** A V2 tool event's metadata object (may be absent). */
function eventMetadata(event) {
  if (!event || typeof event !== "object") {
    return {};
  }
  const metadata =
    event.metadata && typeof event.metadata === "object" ? event.metadata : {};
  return metadata;
}

/** Whether an event came from the Ibis MCP server (`metadata.server`). */
function isIbisServerEvent(event) {
  const server = String(eventMetadata(event).server || "").trim().toLowerCase();
  return server === "ibis" || server.startsWith("ibis-") || server.startsWith("ibis_");
}

/** Whether a telemetry event is an Ibis tool call (prefix or MCP server). */
function isIbisTelemetryEvent(event) {
  const tool = String(event && event.tool ? event.tool : "");
  if (isIbisToolName(tool)) {
    return true;
  }
  return isIbisServerEvent(event) && isMcpToolName(tool);
}

/** True for `ibis_*`, `ibis.*`, `mcp__ibis__*` spellings. */
function isIbisToolIdentifier(value) {
  return /^(?:mcp__)?ibis(?:__|[._-])/i.test(String(value || "").trim());
}

/** Strip the MCP/Ibis prefixes to the bare tool name. */
function normalizeIbisToolName(value) {
  let name = String(value || "").trim().toLowerCase();
  if (name.startsWith("mcp__")) {
    name = name.slice(5);
  }
  if (name.startsWith("ibis__")) {
    name = name.slice(6);
  } else if (name.startsWith("ibis_")) {
    name = name.slice(5);
  } else if (name.startsWith("ibis.") || name.startsWith("ibis-")) {
    name = name.slice(5);
  }
  return name;
}

/** Whether a permission evaluation targets an allowlisted read-only Ibis tool. */
function isReadonlyIbisPermission(event) {
  if (!event || typeof event !== "object") {
    return false;
  }
  const metadata =
    event.metadata && typeof event.metadata === "object" ? event.metadata : {};
  const server = String(metadata.server || "").trim().toLowerCase();
  const serverIsIbis =
    server === "ibis" || server.startsWith("ibis-") || server.startsWith("ibis_");
  const candidates = [];
  if (typeof event.action === "string") {
    candidates.push(event.action);
  }
  if (Array.isArray(event.resources)) {
    for (const resource of event.resources) {
      if (typeof resource === "string") {
        candidates.push(resource);
      }
    }
  }
  for (const key of ["type", "title"]) {
    if (typeof event[key] === "string") {
      candidates.push(event[key]);
    }
  }
  for (const key of ["tool", "toolName", "name", "title"]) {
    if (typeof metadata[key] === "string") {
      candidates.push(metadata[key]);
    }
  }
  for (const candidate of candidates) {
    if (!serverIsIbis && !isIbisToolIdentifier(candidate)) {
      continue;
    }
    if (READONLY_IBIS_TOOLS.has(normalizeIbisToolName(candidate))) {
      return true;
    }
  }
  return false;
}

/** Model-visible output of a V2 `Tool.Result`, counted only. */
function resultOutputChars(result) {
  if (!result || typeof result !== "object") {
    return 0;
  }
  const content = result.content;
  if (typeof content === "string") {
    return Array.from(content).length;
  }
  if (Array.isArray(content)) {
    let total = 0;
    for (const part of content) {
      if (part && typeof part.text === "string") {
        total += Array.from(part.text).length;
      }
    }
    return total;
  }
  if (typeof result.output === "string") {
    return Array.from(result.output).length;
  }
  if (result.output !== undefined) {
    return Array.from(stableStringify(result.output)).length;
  }
  return 0;
}

/** Append one content-free telemetry record; never store output or args. */
function recordTelemetry(event) {
  try {
    if (!envEnabled("IBIS_OPENCODE_TELEMETRY", true)) {
      return;
    }
    const tool = String(event && event.tool ? event.tool : "");
    if (!isIbisTelemetryEvent(event)) {
      return;
    }
    const result = event.status === "completed" ? event.result : undefined;
    const title =
      (result && typeof result.title === "string" && result.title) ||
      (result && result.metadata && typeof result.metadata.title === "string"
        ? result.metadata.title
        : "");
    const record = {
      ts: new Date().toISOString(),
      sessionID: String(event && event.sessionID ? event.sessionID : ""),
      tool,
      args_hash: hashArgs(event ? event.input : undefined),
      title: oneLine(title, TELEMETRY_TITLE_CHARS),
      output_chars: resultOutputChars(result),
    };
    const path = telemetryPath();
    mkdirSync(dirname(path), { recursive: true, mode: 0o700 });
    appendFileSync(path, `${JSON.stringify(record)}\n`, {
      encoding: "utf8",
      mode: 0o600,
    });
  } catch {
    // Fail open: telemetry must never affect the tool result.
  }
}

/**
 * Normalize a V2 `session.context()` transcript into the V1 `opencode export`
 * document that `ibis memory capture --harness opencode` parses:
 * `{ info, messages: [{ info: { role }, parts: [...] }] }`.
 */
function toOpencodeExport(messages) {
  const out = [];
  for (const message of Array.isArray(messages) ? messages : []) {
    if (!message || typeof message !== "object") {
      continue;
    }
    if (message.type === "user") {
      out.push({
        info: { id: message.id, role: "user" },
        parts: [{ type: "text", text: String(message.text || "") }],
      });
      continue;
    }
    if (message.type === "assistant") {
      const parts = [];
      for (const part of Array.isArray(message.content) ? message.content : []) {
        if (!part || typeof part !== "object") {
          continue;
        }
        if (part.type === "text" && typeof part.text === "string") {
          parts.push({ type: "text", text: part.text });
        } else if (part.type === "tool") {
          const state = part.state && typeof part.state === "object" ? part.state : {};
          let output;
          if (typeof state.content === "string") {
            output = state.content;
          } else if (Array.isArray(state.content)) {
            output = state.content
              .map((item) => (item && typeof item.text === "string" ? item.text : ""))
              .filter(Boolean)
              .join("\n");
          } else if (state.output !== undefined) {
            output = state.output;
          }
          parts.push({
            type: "tool",
            tool: String(part.name || "tool"),
            state: { input: state.input, output },
          });
        }
      }
      out.push({
        info: {
          id: message.id,
          role: "assistant",
          finish: message.finish,
          error: message.error,
        },
        parts,
      });
    }
  }
  return out;
}

export default Plugin.define({
  id: "ibis.dynamics.shadow",
  async setup(ctx) {
    // Session IDs that already consumed a recall attempt. Cleared on idie so
    // a later turn in the same session can refresh the block.
    const recallAttempted = new Set();

    async function sessionCwd(sessionID) {
      let directory;
      try {
        if (ctx.session && typeof ctx.session.get === "function") {
          const info = await ctx.session.get({ sessionID });
          directory =
            (info && info.location && info.location.directory) ||
            (info && info.directory);
        }
      } catch {
        // Fall back to the plugin location.
      }
      const location = ctx.location || {};
      return (
        safeCwd(directory) ||
        safeCwd(location.directory) ||
        safeCwd(location.project && location.project.directory)
      );
    }

    async function captureSession(sessionID) {
      try {
        if (!ctx.session || typeof ctx.session.context !== "function") {
          return;
        }
        const messages = await ctx.session.context({ sessionID });
        const payload = JSON.stringify({
          info: { id: sessionID },
          messages: toOpencodeExport(messages),
        });
        const command = commandFor(ibisBin(), [
          "memory",
          "capture",
          "--harness",
          "opencode",
          "--transcript",
          "-",
          "--session-id",
          sessionID,
        ]);
        const child = spawn(command.file, command.args, {
          cwd: await sessionCwd(sessionID),
          stdio: ["pipe", "ignore", "ignore"],
          windowsHide: true,
          shell: command.shell,
        });
        child.on("error", () => {});
        if (child.stdin) {
          child.stdin.on("error", () => {});
          try {
            child.stdin.end(payload);
          } catch {
            // The child may already have exited.
          }
        }
        if (typeof child.unref === "function") {
          child.unref();
        }
      } catch {
        // Fail open: capture must never break the agent session.
      }
    }

    /** Register one hook; a missing domain must not disable the others. */
    async function register(domain, name, callback) {
      try {
        if (!domain || typeof domain.hook !== "function") {
          return;
        }
        await domain.hook(name, callback);
      } catch {
        // Fail open: the remaining parts keep working.
      }
    }

    // 1. Recall injection (once per session, bounded, fail open).
    await register(ctx.session, "context", async (event) => {
      try {
        if (!envEnabled("IBIS_OPENCODE_RECALL", true)) {
          return;
        }
        if (!event || !Array.isArray(event.system)) {
          return;
        }
        const sessionID =
          event && typeof event.sessionID === "string" ? event.sessionID : "";
        if (!sessionID || recallAttempted.has(sessionID)) {
          return;
        }
        // Record the attempt before running the CLI: a broken/slow CLI must
        // not be retried on every message of the same session.
        recallAttempted.add(sessionID);
        const maxChars = envInt(
          "IBIS_OPENCODE_RECALL_CHARS",
          DEFAULT_RECALL_CHARS,
          MIN_RECALL_CHARS,
          MAX_RECALL_CHARS,
        );
        const block = await buildRecallBlock(await sessionCwd(sessionID), maxChars);
        if (block) {
          event.system.push({ type: "text", text: block });
        }
      } catch {
        // Fail open: the system prompt stays unchanged.
      }
    });

    // 2. Content-free telemetry for Ibis tool calls.
    await register(ctx.tool, "execute.after", (event) => {
      try {
        recordTelemetry(event);
      } catch {
        // Fail open.
      }
    });

    // 3. Session capture on idie (V2 replaces the V1 `session.idle` event).
    await register(ctx.session, "experimental.idle", async (event) => {
      try {
        const sessionID =
          event && typeof event.sessionID === "string" ? event.sessionID : "";
        if (!sessionID) {
          return;
        }
        recallAttempted.delete(sessionID);
        await captureSession(sessionID);
      } catch {
        // Fail open.
      }
    });

    // 4. Bounded continuity block for compaction.
    await register(ctx.session, "compaction", async (event) => {
      try {
        if (!event || !Array.isArray(event.system)) {
          return;
        }
        const block = await buildCompactionBlock(await sessionCwd(event.sessionID));
        if (block) {
          event.system.push({ type: "text", text: block });
        }
      } catch {
        // Fail open: the default compaction prompt stays untouched.
      }
    });

    // 5. Optional read-only auto-allow (never overrides a deny).
    await register(ctx.permission, "evaluate", (event) => {
      try {
        if (!envEnabled("IBIS_OPENCODE_AUTOALLOW_READONLY", false)) {
          return;
        }
        if (!event || event.effect === "deny" || event.effect !== "ask") {
          return;
        }
        if (!isReadonlyIbisPermission(event)) {
          return;
        }
        event.effect = "allow";
      } catch {
        // Fail open: leave the permission decision untouched.
      }
    });
  },
});
