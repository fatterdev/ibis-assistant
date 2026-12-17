#!/usr/bin/env node
/**
 * OpenCode dynamics plugin smoke — self-contained, no OpenCode, no daemon,
 * no network and no services.
 *
 * A temporary `ibis` wrapper (a `.cmd` on Windows, a shell script elsewhere)
 * runs a Node stub that:
 *  - prints a known, oversized recall block for `memory session`;
 *  - records the capture payload for `memory capture`;
 *  - fails on demand through `IBIS_SMOKE_FAIL=1`.
 *
 * The smoke then drives the real plugin hooks with a fake OpenCode context and
 * checks recall-once, telemetry shape, compaction, capture, permissions and
 * fail-open behavior.
 *
 * Usage: node scripts/smoke-opencode-plugin.mjs [repoRoot]
 */

import {
  chmodSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const root = process.argv[2] || join(here, "..");
const pluginPath = join(root, "opencode-plugin", "ibis-dynamics.js");

let pass = 0;
let fail = 0;

function check(name, ok, detail = "") {
  if (ok) {
    pass += 1;
    console.log(`PASS | ${name}${detail ? ` | ${detail}` : ""}`);
  } else {
    fail += 1;
    console.log(`FAIL | ${name}${detail ? ` | ${detail}` : ""}`);
  }
}

function readJsonl(path) {
  try {
    return readFileSync(path, "utf8")
      .split(/\r?\n/)
      .filter((line) => line.trim())
      .map((line) => JSON.parse(line));
  } catch {
    return [];
  }
}

async function waitFor(fn, timeoutMs) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const value = fn();
    if (value) {
      return value;
    }
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  return null;
}

const savedEnv = new Map();
function setEnv(name, value) {
  if (!savedEnv.has(name)) {
    savedEnv.set(name, process.env[name]);
  }
  if (value === undefined) {
    delete process.env[name];
  } else {
    process.env[name] = value;
  }
}
function restoreEnv() {
  for (const [name, value] of savedEnv) {
    if (value === undefined) {
      delete process.env[name];
    } else {
      process.env[name] = value;
    }
  }
}

const STUB_SOURCE = `
import { appendFileSync } from "node:fs";

const args = process.argv.slice(2);
const log = process.env.IBIS_SMOKE_LOG;
if (log) {
  appendFileSync(log, JSON.stringify(args) + "\\n");
}

if (process.env.IBIS_SMOKE_FAIL === "1") {
  process.stderr.write("ibis stub: forced failure\\n");
  process.exit(1);
}

if (args[0] === "memory" && args[1] === "session") {
  process.stdout.write("RECALL_MARKER: - [rule] " + "x".repeat(900) + "\\n");
} else if (args[0] === "memory" && args[1] === "capture") {
  let payload = "";
  process.stdin.setEncoding("utf8");
  process.stdin.on("data", (chunk) => {
    payload += chunk;
  });
  process.stdin.on("end", () => {
    const out = process.env.IBIS_SMOKE_CAPTURE;
    if (out) {
      appendFileSync(out, payload + "\\n");
    }
    process.exit(0);
  });
} else {
  process.exit(0);
}
`;

async function call(hooks, name, input, output) {
  try {
    await hooks[name](input, output);
    return true;
  } catch (error) {
    check(
      `${name} does not throw`,
      false,
      error && error.message ? error.message : String(error),
    );
    return false;
  }
}

let tempRoot;
try {
  tempRoot = mkdtempSync(join(tmpdir(), "ibis-dynamics-smoke-"));
  const workspace = join(tempRoot, "workspace");
  mkdirSync(workspace, { recursive: true });

  const stubScript = join(tempRoot, "ibis-stub.mjs");
  writeFileSync(stubScript, STUB_SOURCE, "utf8");
  const stubLog = join(tempRoot, "invocations.jsonl");
  const captureLog = join(tempRoot, "captures.jsonl");
  const localAppData = join(tempRoot, "localappdata");
  const eventsPath = join(localAppData, "ibis", "opencode", "events.jsonl");

  const binPath =
    process.platform === "win32"
      ? join(tempRoot, "ibis-stub.cmd")
      : join(tempRoot, "ibis-stub");
  if (process.platform === "win32") {
    writeFileSync(
      binPath,
      `@echo off\r\n"${process.execPath}" "${stubScript}" %*\r\n`,
      "ascii",
    );
  } else {
    writeFileSync(
      binPath,
      `#!/bin/sh\nexec "${process.execPath}" "${stubScript}" "$@"\n`,
      "utf8",
    );
    chmodSync(binPath, 0o755);
  }

  setEnv("IBIS_BIN", binPath);
  setEnv("IBIS_OPENCODE_RECALL", "1");
  setEnv("IBIS_OPENCODE_RECALL_CHARS", "2400");
  setEnv("IBIS_OPENCODE_TELEMETRY", "1");
  setEnv("IBIS_OPENCODE_AUTOALLOW_READONLY", undefined);
  setEnv("LOCALAPPDATA", localAppData);
  setEnv("IBIS_SMOKE_LOG", stubLog);
  setEnv("IBIS_SMOKE_CAPTURE", captureLog);
  setEnv("IBIS_SMOKE_FAIL", undefined);

  const messages = [
    { info: { id: "msg_1", role: "user" }, parts: [{ type: "text", text: "hello" }] },
    {
      info: { id: "msg_2", role: "assistant" },
      parts: [{ type: "text", text: "hi" }],
    },
  ];
  const client = {
    session: {
      messages: async () => ({ data: messages }),
    },
    app: { log: async () => true },
  };

  const mod = await import(pathToFileURL(pluginPath).href);
  const hooks = await mod.IbisDynamics({
    client,
    directory: workspace,
    worktree: workspace,
    project: { id: "smoke" },
    serverUrl: new URL("http://127.0.0.1:1"),
    $: () => {},
  });

  const requiredHooks = [
    "event",
    "tool.execute.after",
    "experimental.chat.system.transform",
    "experimental.session.compacting",
    "permission.ask",
  ];
  for (const name of requiredHooks) {
    check(`hook ${name} exists`, typeof hooks[name] === "function");
  }

  // ---------- recall injection ----------
  const system1 = { system: ["base system"] };
  await call(
    hooks,
    "experimental.chat.system.transform",
    { sessionID: "ses_smoke_1", model: {} },
    system1,
  );
  check(
    "recall appends the stub block",
    system1.system.length === 2 && system1.system[1].includes("RECALL_MARKER"),
    `${system1.system.length} system blocks`,
  );

  const system2 = { system: ["base system"] };
  await call(
    hooks,
    "experimental.chat.system.transform",
    { sessionID: "ses_smoke_1", model: {} },
    system2,
  );
  check(
    "recall is not appended twice for the same session",
    system2.system.length === 1,
    `${system2.system.length} system blocks`,
  );

  const system3 = { system: [] };
  await call(
    hooks,
    "experimental.chat.system.transform",
    { sessionID: "ses_smoke_2", model: {} },
    system3,
  );
  check(
    "recall is tracked per session",
    system3.system.length === 1 && system3.system[0].includes("RECALL_MARKER"),
  );

  const recallCalls = readJsonl(stubLog).filter(
    (args) => args[0] === "memory" && args[1] === "session",
  );
  const recallArgs = recallCalls[0] || [];
  const flag = (name) => {
    const index = recallArgs.indexOf(name);
    return index === -1 ? undefined : recallArgs[index + 1];
  };
  check(
    "recall runs the bounded team command",
    recallCalls.length === 2 &&
      flag("--format") === "text" &&
      flag("--limit") === "5" &&
      flag("--max-chars") === "2400" &&
      flag("--workspace") === workspace,
    recallCalls.length ? recallArgs.join(" ") : "no recall invocation",
  );

  // The plugin, not the stub, enforces the cap.
  setEnv("IBIS_OPENCODE_RECALL_CHARS", "200");
  const capped = { system: [] };
  await call(
    hooks,
    "experimental.chat.system.transform",
    { sessionID: "ses_smoke_cap", model: {} },
    capped,
  );
  const cappedChars = Array.from(capped.system[0] || "").length;
  check(
    "recall block is capped by code points",
    cappedChars > 0 && cappedChars <= 200,
    `${cappedChars} chars`,
  );
  setEnv("IBIS_OPENCODE_RECALL_CHARS", "2400");

  // ---------- telemetry ----------
  rmSync(eventsPath, { force: true });
  await call(
    hooks,
    "tool.execute.after",
    {
      tool: "ibis_memory_search",
      sessionID: "ses_smoke_1",
      callID: "call_1",
      args: { query: "secret-query", limit: 5 },
    },
    { title: "ibis_memory_search", output: "SECRET RAW OUTPUT", metadata: {} },
  );
  await call(
    hooks,
    "tool.execute.after",
    {
      tool: "bash",
      sessionID: "ses_smoke_1",
      callID: "call_2",
      args: { command: "echo secret" },
    },
    { title: "bash", output: "secret", metadata: {} },
  );

  const records = readJsonl(eventsPath);
  const record = records[0] || {};
  check(
    "telemetry writes exactly one Ibis record",
    records.length === 1,
    `${records.length} records`,
  );
  check(
    "telemetry record shape is content-free",
    typeof record.ts === "string" &&
      record.sessionID === "ses_smoke_1" &&
      record.tool === "ibis_memory_search" &&
      typeof record.args_hash === "string" &&
      record.args_hash.length === 16 &&
      record.title === "ibis_memory_search" &&
      record.output_chars === Array.from("SECRET RAW OUTPUT").length,
    JSON.stringify(record),
  );
  let eventsRaw = "";
  try {
    eventsRaw = readFileSync(eventsPath, "utf8");
  } catch {
    /* below */
  }
  check(
    "telemetry stores no raw output or arguments",
    Boolean(eventsRaw) &&
      !eventsRaw.includes("SECRET RAW OUTPUT") &&
      !eventsRaw.includes("secret-query"),
  );

  rmSync(eventsPath, { force: true });
  setEnv("IBIS_OPENCODE_TELEMETRY", "0");
  await call(
    hooks,
    "tool.execute.after",
    {
      tool: "ibis_memory_search",
      sessionID: "ses_smoke_1",
      callID: "call_3",
      args: {},
    },
    { title: "ibis_memory_search", output: "ignored", metadata: {} },
  );
  check("telemetry opt-out writes nothing", !existsSync(eventsPath));
  setEnv("IBIS_OPENCODE_TELEMETRY", "1");

  // ---------- compaction ----------
  const compaction = { context: ["existing compaction context"] };
  await call(
    hooks,
    "experimental.session.compacting",
    { sessionID: "ses_smoke_1" },
    compaction,
  );
  check(
    "compaction appends bounded context",
    compaction.context.length === 2 &&
      compaction.context[1].includes("RECALL_MARKER"),
    `${compaction.context.length} context blocks`,
  );
  const compactionCalls = readJsonl(stubLog).filter(
    (args) =>
      args[0] === "memory" &&
      args[1] === "session" &&
      args[args.indexOf("--max-chars") + 1] === "1600",
  );
  check(
    "compaction uses the bounded 1600-char command",
    compactionCalls.length === 1 &&
      compactionCalls[0][compactionCalls[0].indexOf("--limit") + 1] === "5" &&
      compactionCalls[0][compactionCalls[0].indexOf("--workspace") + 1] === workspace,
    compactionCalls.length ? compactionCalls[0].join(" ") : "no compaction invocation",
  );

  // ---------- fail-open ----------
  setEnv("IBIS_SMOKE_FAIL", "1");
  const failedSystem = { system: ["base system"] };
  await call(
    hooks,
    "experimental.chat.system.transform",
    { sessionID: "ses_smoke_fail", model: {} },
    failedSystem,
  );
  check(
    "recall fails open when the CLI fails",
    failedSystem.system.length === 1,
    `${failedSystem.system.length} system blocks`,
  );

  const failedCompaction = { context: ["existing compaction context"] };
  await call(
    hooks,
    "experimental.session.compacting",
    { sessionID: "ses_smoke_fail" },
    failedCompaction,
  );
  check(
    "compaction fails open when the CLI fails",
    failedCompaction.context.length === 1,
    `${failedCompaction.context.length} context blocks`,
  );
  setEnv("IBIS_SMOKE_FAIL", undefined);

  const blockedBase = join(tempRoot, "blocked-localappdata");
  writeFileSync(blockedBase, "not a directory", "utf8");
  setEnv("LOCALAPPDATA", blockedBase);
  let telemetryThrew = false;
  try {
    await hooks["tool.execute.after"](
      {
        tool: "ibis_memory_search",
        sessionID: "ses_smoke_fail",
        callID: "call_fail",
        args: {},
      },
      { title: "ibis_memory_search", output: "ignored", metadata: {} },
    );
  } catch {
    telemetryThrew = true;
  }
  check("telemetry fails open on an unwritable path", !telemetryThrew);
  setEnv("LOCALAPPDATA", localAppData);

  const originalMessages = client.session.messages;
  client.session.messages = async () => {
    throw new Error("forced messages failure");
  };
  const capturesBefore = readJsonl(captureLog).length;
  let captureThrew = false;
  try {
    await hooks.event({
      event: { type: "session.idle", properties: { sessionID: "ses_smoke_fail" } },
    });
  } catch {
    captureThrew = true;
  }
  check("capture fails open when the session API throws", !captureThrew);
  await new Promise((resolve) => setTimeout(resolve, 100));
  check(
    "capture writes nothing after an API failure",
    readJsonl(captureLog).length === capturesBefore,
  );
  client.session.messages = originalMessages;

  // ---------- capture ----------
  await call(hooks, "event", {
    event: { type: "session.idle", properties: { sessionID: "ses_smoke_1" } },
  });
  const captured = await waitFor(() => {
    const lines = readJsonl(captureLog);
    return lines.length > 0 ? lines : null;
  }, 5000);
  const capturedPayload = captured ? captured[0] : {};
  check(
    "capture pipes the OpenCode transcript to the CLI",
    capturedPayload.info &&
      capturedPayload.info.id === "ses_smoke_1" &&
      Array.isArray(capturedPayload.messages) &&
      capturedPayload.messages.length === 2,
    captured ? `${capturedPayload.messages.length} messages` : "no capture",
  );

  // `session.idle` clears the recall attempt for the next turn.
  const refreshed = { system: [] };
  await call(
    hooks,
    "experimental.chat.system.transform",
    { sessionID: "ses_smoke_1", model: {} },
    refreshed,
  );
  check(
    "session.idle resets recall for the next turn",
    refreshed.system.length === 1 && refreshed.system[0].includes("RECALL_MARKER"),
  );

  // ---------- optional permission auto-allow ----------
  const permission = (extra = {}) => ({
    id: "perm_1",
    type: "mcp__ibis__memory_search",
    sessionID: "ses_smoke_1",
    messageID: "msg_1",
    title: "memory_search",
    metadata: {},
    time: { created: Date.now() },
    ...extra,
  });

  const defaultAsk = { status: "ask" };
  await call(hooks, "permission.ask", permission(), defaultAsk);
  check("permission auto-allow is off by default", defaultAsk.status === "ask");

  setEnv("IBIS_OPENCODE_AUTOALLOW_READONLY", "1");
  const allowed = { status: "ask" };
  await call(hooks, "permission.ask", permission(), allowed);
  check(
    "permission auto-allows an allowlisted read-only Ibis tool",
    allowed.status === "allow",
  );

  const denied = { status: "deny" };
  await call(hooks, "permission.ask", permission(), denied);
  check("permission never overrides deny", denied.status === "deny");

  const mutating = { status: "ask" };
  await call(hooks, "permission.ask", permission({ type: "ibis_memory_delete" }), mutating);
  check("permission leaves mutating tools alone", mutating.status === "ask");

  const other = { status: "ask" };
  await call(hooks, "permission.ask", permission({ type: "bash" }), other);
  check("permission leaves non-Ibis tools alone", other.status === "ask");

  const serverForm = { status: "ask" };
  await call(
    hooks,
    "permission.ask",
    permission({
      type: "mcp",
      title: "load_session_context",
      metadata: { server: "ibis", tool: "load_session_context" },
    }),
    serverForm,
  );
  check(
    "permission recognizes server + tool metadata",
    serverForm.status === "allow",
  );
  setEnv("IBIS_OPENCODE_AUTOALLOW_READONLY", undefined);

  // ---------- recall opt-out ----------
  setEnv("IBIS_OPENCODE_RECALL", "0");
  const recallOff = { system: ["base system"] };
  await call(
    hooks,
    "experimental.chat.system.transform",
    { sessionID: "ses_smoke_off", model: {} },
    recallOff,
  );
  check(
    "recall opt-out leaves the system prompt unchanged",
    recallOff.system.length === 1,
  );
  setEnv("IBIS_OPENCODE_RECALL", "1");
} catch (error) {
  check(
    "smoke completed without an unexpected error",
    false,
    error && error.stack ? error.stack : String(error),
  );
} finally {
  restoreEnv();
  if (tempRoot) {
    try {
      rmSync(tempRoot, { recursive: true, force: true });
    } catch {
      // Best-effort cleanup; a lingering capture child must not fail the smoke.
    }
  }
}

console.log("");
console.log(`OpenCode dynamics plugin smoke: ${pass} PASS, ${fail} FAIL`);
process.exitCode = fail === 0 ? 0 : 1;
