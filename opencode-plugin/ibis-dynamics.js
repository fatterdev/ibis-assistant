/**
 * Ibis Assistant — OpenCode dynamics plugin.
 *
 * Four independent, fail-open parts:
 *
 *  1. `experimental.chat.system.transform` injects a bounded team recall block
 *     once per session (at most one CLI attempt per session/turn).
 *  2. `tool.execute.after` appends a content-free JSONL record for Ibis tool
 *     calls to `%LOCALAPPDATA%\ibis\opencode\events.jsonl`.
 *  3. `event` (`session.idle`) captures the session transcript through
 *     `ibis memory capture --harness opencode --transcript -`.
 *  4. `experimental.session.compacting` appends a bounded continuity block.
 *
 * The optional `permission.ask` hook auto-allows a small read-only Ibis tool
 * allowlist only when `IBIS_OPENCODE_AUTOALLOW_READONLY=1`.
 *
 * This plugin already captures on `session.idle`: install either this file or
 * `ibis-capture.js`, not both.
 *
 * The plugin is plain ESM with no build step and no runtime dependency beyond
 * Node built-ins. It never prints to stdout and never throws out of a hook.
 */

import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { appendFileSync, existsSync, mkdirSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";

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
  return join(tmpdir(), "ibis", "opencode", "events.jsonl");
}

/** An Ibis MCP tool is named `ibis_*` (or otherwise carries `ibis`). */
function isIbisToolName(value) {
  const name = String(value || "").toLowerCase();
  return name.startsWith("ibis_") || name.includes("ibis");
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

/** Whether a permission request targets an allowlisted read-only Ibis tool. */
function isReadonlyIbisPermission(input) {
  if (!input || typeof input !== "object") {
    return false;
  }
  const metadata =
    input.metadata && typeof input.metadata === "object" ? input.metadata : {};
  const server = String(metadata.server || "").trim().toLowerCase();
  const serverIsIbis =
    server === "ibis" || server.startsWith("ibis-") || server.startsWith("ibis_");
  const candidates = [];
  for (const key of ["type", "title"]) {
    if (typeof input[key] === "string") {
      candidates.push(input[key]);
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

/** Append one content-free telemetry record; never store output or args. */
function recordTelemetry(input, output) {
  try {
    if (!envEnabled("IBIS_OPENCODE_TELEMETRY", true)) {
      return;
    }
    const tool = String(input && input.tool ? input.tool : "");
    if (!isIbisToolName(tool)) {
      return;
    }
    const record = {
      ts: new Date().toISOString(),
      sessionID: String(input && input.sessionID ? input.sessionID : ""),
      tool,
      args_hash: hashArgs(input ? input.args : undefined),
      title: oneLine(output && output.title, TELEMETRY_TITLE_CHARS),
      output_chars: Array.from(
        String(output && output.output !== undefined ? output.output : ""),
      ).length,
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

export const IbisDynamics = async ({ client, directory, worktree } = {}) => {
  // Session IDs that already consumed a recall attempt. Cleared on
  // `session.idle` so a later turn in the same session can refresh the block.
  const recallAttempted = new Set();

  function currentCwd() {
    return safeCwd(directory) || safeCwd(worktree);
  }

  async function captureSession(sessionID) {
    try {
      if (
        !client ||
        !client.session ||
        typeof client.session.messages !== "function"
      ) {
        return;
      }
      const result = await client.session.messages({ path: { id: sessionID } });
      const messages = (result && result.data) || [];
      const payload = JSON.stringify({ info: { id: sessionID }, messages });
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
        cwd: currentCwd(),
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

  return {
    event: async ({ event } = {}) => {
      try {
        if (!event || event.type !== "session.idle") {
          return;
        }
        const sessionID = event.properties && event.properties.sessionID;
        if (typeof sessionID !== "string" || !sessionID) {
          return;
        }
        recallAttempted.delete(sessionID);
        await captureSession(sessionID);
      } catch {
        // Fail open.
      }
    },

    "tool.execute.after": async (input, output) => {
      try {
        recordTelemetry(input, output);
      } catch {
        // Fail open.
      }
    },

    "experimental.chat.system.transform": async (input, output) => {
      try {
        if (!envEnabled("IBIS_OPENCODE_RECALL", true)) {
          return;
        }
        if (!output || !Array.isArray(output.system)) {
          return;
        }
        const sessionID =
          input && typeof input.sessionID === "string" ? input.sessionID : "";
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
        const block = await buildRecallBlock(currentCwd(), maxChars);
        if (block) {
          output.system.push(block);
        }
      } catch {
        // Fail open: the system prompt stays unchanged.
      }
    },

    "experimental.session.compacting": async (input, output) => {
      try {
        if (!output) {
          return;
        }
        if (!Array.isArray(output.context)) {
          output.context = [];
        }
        const block = await buildCompactionBlock(currentCwd());
        if (block) {
          output.context.push(block);
        }
      } catch {
        // Fail open: the default compaction prompt stays untouched.
      }
    },

    "permission.ask": async (input, output) => {
      try {
        if (!envEnabled("IBIS_OPENCODE_AUTOALLOW_READONLY", false)) {
          return;
        }
        if (!output || output.status !== "ask") {
          return;
        }
        if (!isReadonlyIbisPermission(input)) {
          return;
        }
        output.status = "allow";
      } catch {
        // Fail open: leave the permission decision untouched.
      }
    },
  };
};
