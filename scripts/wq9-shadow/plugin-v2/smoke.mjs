/**
 * Smoke test for the V2 shadow plugin (no OpenCode server required).
 *
 * It stubs `@opencode/plugin`, builds a fake plugin context that captures the
 * registered hooks, and drives every part of `index.js` against a fake `ibis`
 * CLI written to a temp directory.
 *
 * Run: `node smoke.mjs`
 */

import { registerHooks } from "node:module";
import { appendFileSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

registerHooks({
  resolve(specifier, context, next) {
    if (specifier === "@opencode/plugin") {
      const source = "export const Plugin = { define: (plugin) => plugin };";
      return {
        url: `data:text/javascript,${encodeURIComponent(source)}`,
        shortCircuit: true,
      };
    }
    return next(specifier, context);
  },
});

const root = join(tmpdir(), `ibis-wq9-plugin-v2-smoke-${process.pid}`);
const stubDir = join(root, "stub");
const localAppData = join(root, "localappdata");
mkdirSync(stubDir, { recursive: true });
mkdirSync(localAppData, { recursive: true });

// ---------------------------------------------------------------------------
// Fake CLI: `memory session` prints 3000 chars; `memory capture` stores stdin.
// ---------------------------------------------------------------------------

const stubScript = join(stubDir, "stub.mjs");
writeFileSync(
  stubScript,
  [
    'import { appendFileSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";',
    'import { join } from "node:path";',
    "const dir = process.env.STUB_DIR;",
    "const args = process.argv.slice(2);",
    'mkdirSync(dir, { recursive: true });',
    "if (args.includes('capture')) {",
    "  const payload = readFileSync(0, 'utf8');",
    "  writeFileSync(join(dir, 'capture.json'), payload, 'utf8');",
    "  appendFileSync(join(dir, 'capture.log'), 'capture\\n');",
    "} else {",
    "  appendFileSync(join(dir, 'recall.log'), 'recall\\n');",
    "  writeFileSync(1, 'R'.repeat(3000));",
    "}",
  ].join("\n"),
  "utf8",
);

const stubCmd = join(stubDir, "ibis.cmd");
writeFileSync(
  stubCmd,
  `@echo off\r\nnode "${stubScript}" %*\r\n`,
  "utf8",
);

process.env.STUB_DIR = stubDir;

// ---------------------------------------------------------------------------
// Import the plugin (module top pins the shadow environment).
// ---------------------------------------------------------------------------

const { default: plugin } = await import("./index.js");

let failures = 0;
function check(name, ok, detail) {
  if (ok) {
    console.log(`PASS ${name}`);
  } else {
    failures += 1;
    console.log(`FAIL ${name}${detail === undefined ? "" : ` -> ${detail}`}`);
  }
}

// 1. Pinned environment (must happen before the smoke overrides anything).
check("pin IBIS_BIN", /ibis-shadow-wq9\\bin\\ibis\.exe$/.test(process.env.IBIS_BIN));
check(
  "pin IBIS_DATA_DIR",
  process.env.IBIS_DATA_DIR === "C:\\Users\\fabio\\.local\\share\\opencode\\ibis-shadow-wq9",
);
check("pin IBIS_MCP_URL", process.env.IBIS_MCP_URL === "http://127.0.0.1:3031/mcp");
check("pin RUNTIME_MODE", process.env.RUNTIME_MODE === "plugin");
check("pin recall", process.env.IBIS_OPENCODE_RECALL === "1");
check("pin recall chars", process.env.IBIS_OPENCODE_RECALL_CHARS === "2400");
check("pin telemetry", process.env.IBIS_OPENCODE_TELEMETRY === "1");
check("pin autoallow", process.env.IBIS_OPENCODE_AUTOALLOW_READONLY === "0");

// ---------------------------------------------------------------------------
// Fake context that captures every registered hook.
// ---------------------------------------------------------------------------

const hooks = new Map();
function domain(name) {
  return {
    hook: async (hookName, callback) => {
      hooks.set(`${name}:${hookName}`, callback);
      return { dispose: async () => {} };
    },
  };
}

const workdir = join(root, "workspace");
mkdirSync(workdir, { recursive: true });

let sessionGetThrows = false;
let transcript = [
  {
    id: "msg_user",
    type: "user",
    time: { created: 1 },
    text: "hello from the user",
  },
  {
    id: "msg_system",
    type: "system",
    time: { created: 2 },
    text: "skipped",
  },
  {
    id: "msg_assistant",
    type: "assistant",
    time: { created: 3 },
    finish: "stop",
    content: [
      { type: "text", text: "hello from the assistant" },
      {
        type: "tool",
        id: "call_1",
        name: "ibis_memory_search",
        state: {
          status: "completed",
          input: { query: "SECRET_INPUT" },
          content: [{ type: "text", text: "tool output" }],
        },
      },
    ],
  },
];

const ctx = {
  app: { version: "2.4.1" },
  location: { directory: workdir, project: { id: "p1", directory: workdir, canonical: workdir } },
  options: {},
  session: {
    ...domain("session"),
    get: async ({ sessionID }) => {
      if (sessionGetThrows) {
        throw new Error("boom");
      }
      return { id: sessionID, location: { directory: workdir } };
    },
    context: async () => transcript,
  },
  tool: domain("tool"),
  permission: domain("permission"),
  event: { subscribe: () => ({}) },
};

await plugin.setup(ctx);

check("hook session:context", typeof hooks.get("session:context") === "function");
check("hook tool:execute.after", typeof hooks.get("tool:execute.after") === "function");
check("hook session:experimental.idle", typeof hooks.get("session:experimental.idle") === "function");
check("hook session:compaction", typeof hooks.get("session:compaction") === "function");
check("hook permission:evaluate", typeof hooks.get("permission:evaluate") === "function");

// From here on, use the fake CLI and a temp telemetry file.
process.env.IBIS_BIN = stubCmd;
process.env.LOCALAPPDATA = localAppData;

function countLines(path) {
  if (!existsSync(path)) {
    return 0;
  }
  return readFileSync(path, "utf8").split("\n").filter(Boolean).length;
}

// ---------------------------------------------------------------------------
// 2. Recall: once per session, bounded, refreshed after idie.
// ---------------------------------------------------------------------------

const recallLog = join(stubDir, "recall.log");
const idle = hooks.get("session:experimental.idle");

const system1 = [];
await hooks.get("session:context")({
  sessionID: "ses_recall",
  system: system1,
  messages: [],
  options: {},
});
await hooks.get("session:context")({
  sessionID: "ses_recall",
  system: system1,
  messages: [],
  options: {},
});
check("recall pushes one block", system1.length === 1, `got ${system1.length}`);
check(
  "recall block is bounded",
  system1[0] && Array.from(system1[0].text).length <= 2400,
  system1[0] ? Array.from(system1[0].text).length : "missing",
);
check(
  "recall block prefix",
  system1[0] && system1[0].text.startsWith("Ibis recall (team memory; bounded):\n"),
);
check("recall runs the CLI once", countLines(recallLog) === 1, `got ${countLines(recallLog)}`);

await idle({ sessionID: "ses_recall", background: [] });
const system2 = [];
await hooks.get("session:context")({
  sessionID: "ses_recall",
  system: system2,
  messages: [],
  options: {},
});
check("recall refreshes after idie", system2.length === 1);
check("recall runs the CLI twice", countLines(recallLog) === 2, `got ${countLines(recallLog)}`);

// ---------------------------------------------------------------------------
// 3. Session capture: normalized V1 export shape, via stdin.
// ---------------------------------------------------------------------------

const capturePath = join(stubDir, "capture.json");
const deadline = Date.now() + 5000;
while (!existsSync(capturePath) && Date.now() < deadline) {
  await new Promise((resolve) => setTimeout(resolve, 25));
}
check("capture writes a transcript", existsSync(capturePath));
if (existsSync(capturePath)) {
  const captured = JSON.parse(readFileSync(capturePath, "utf8"));
  check("capture info.id", captured.info && captured.info.id === "ses_recall");
  check("capture skips system messages", captured.messages.length === 2, `got ${captured.messages.length}`);
  check("capture user role", captured.messages[0].info.role === "user");
  check("capture assistant role", captured.messages[1].info.role === "assistant");
  check(
    "capture assistant text",
    captured.messages[1].parts.some((part) => part.type === "text" && part.text === "hello from the assistant"),
  );
  const toolPart = captured.messages[1].parts.find((part) => part.type === "tool");
  check(
    "capture tool part",
    toolPart &&
      toolPart.tool === "ibis_memory_search" &&
      toolPart.state.output === "tool output" &&
      toolPart.state.input.query === "SECRET_INPUT",
  );
}

// ---------------------------------------------------------------------------
// 4. Compaction: bounded continuity block.
// ---------------------------------------------------------------------------

const compactionSystem = [];
await hooks.get("session:compaction")({
  sessionID: "ses_compaction",
  system: compactionSystem,
  messages: [],
  options: {},
});
check("compaction pushes one block", compactionSystem.length === 1);
check(
  "compaction block is bounded",
  compactionSystem[0] && Array.from(compactionSystem[0].text).length <= 1600,
  compactionSystem[0] ? Array.from(compactionSystem[0].text).length : "missing",
);
check(
  "compaction block prefix",
  compactionSystem[0] &&
    compactionSystem[0].text.startsWith("Ibis context carried across compaction (team memory; bounded):\n"),
);

// ---------------------------------------------------------------------------
// 5. Permission: allowlist / deny / non-ibis / env gate.
// ---------------------------------------------------------------------------

const evaluate = hooks.get("permission:evaluate");
process.env.IBIS_OPENCODE_AUTOALLOW_READONLY = "1";

const allowEvent = {
  sessionID: "ses_perm",
  action: "tool",
  resources: ["ibis_memory_search"],
  effect: "ask",
};
await evaluate(allowEvent);
check("permission allows read-only ibis", allowEvent.effect === "allow", allowEvent.effect);

const denyEvent = {
  sessionID: "ses_perm",
  action: "tool",
  resources: ["ibis_memory_search"],
  effect: "deny",
};
await evaluate(denyEvent);
check("permission never overrides deny", denyEvent.effect === "deny", denyEvent.effect);

const mutatingEvent = {
  sessionID: "ses_perm",
  action: "tool",
  resources: ["ibis_memory_write"],
  effect: "ask",
};
await evaluate(mutatingEvent);
check("permission skips mutating tools", mutatingEvent.effect === "ask", mutatingEvent.effect);

const otherEvent = { sessionID: "ses_perm", action: "read", resources: ["src/main.rs"], effect: "ask" };
await evaluate(otherEvent);
check("permission skips non-ibis", otherEvent.effect === "ask", otherEvent.effect);

process.env.IBIS_OPENCODE_AUTOALLOW_READONLY = "0";
const gatedEvent = {
  sessionID: "ses_perm",
  action: "tool",
  resources: ["ibis_memory_search"],
  effect: "ask",
};
await evaluate(gatedEvent);
check("permission is opt-in", gatedEvent.effect === "ask", gatedEvent.effect);

// ---------------------------------------------------------------------------
// 6. Telemetry: exact shape, content-free.
// ---------------------------------------------------------------------------

const telemetryFile = join(localAppData, "ibis", "opencode", "events.jsonl");
const telemetry = hooks.get("tool:execute.after");

await telemetry({
  tool: "ibis_memory_search",
  sessionID: "ses_telemetry",
  input: { query: "SECRET_QUERY" },
  status: "completed",
  result: {
    content: [{ type: "text", text: "SECRET_OUTPUT" }],
    metadata: { title: "  Hello\n  world  " },
  },
});

const lines = existsSync(telemetryFile) ? readFileSync(telemetryFile, "utf8").trim().split("\n") : [];
check("telemetry writes one record", lines.length === 1, `got ${lines.length}`);
if (lines.length === 1) {
  const record = JSON.parse(lines[0]);
  check(
    "telemetry keys",
    JSON.stringify(Object.keys(record).sort()) ===
      JSON.stringify(["args_hash", "output_chars", "sessionID", "title", "tool", "ts"]),
    JSON.stringify(Object.keys(record).sort()),
  );
  check("telemetry ts", !Number.isNaN(Date.parse(record.ts)));
  check("telemetry session", record.sessionID === "ses_telemetry");
  check("telemetry tool", record.tool === "ibis_memory_search");
  check("telemetry args hash", /^[0-9a-f]{16}$/.test(record.args_hash), record.args_hash);
  check("telemetry title", record.title === "Hello world", record.title);
  check("telemetry output chars", record.output_chars === 13, record.output_chars);
  check("telemetry is content-free", !lines[0].includes("SECRET"));
}

await telemetry({
  tool: "read",
  sessionID: "ses_telemetry",
  input: { filePath: "src/main.rs" },
  status: "completed",
  result: { content: "ok" },
});
check("telemetry skips non-ibis tools", countLines(telemetryFile) === 1);

// V2 hosts report MCP tools by their bare name (`memory_search`), carrying the
// server as `metadata.server`; a prefix-only filter dropped every Ibis MCP call.
await telemetry({
  tool: "memory_search",
  sessionID: "ses_telemetry",
  input: { query: "SECRET_QUERY" },
  status: "completed",
  metadata: { server: "ibis" },
  result: { content: [{ type: "text", text: "SECRET_OUTPUT" }] },
});
check(
  "telemetry records a bare Ibis MCP tool (metadata.server)",
  countLines(telemetryFile) === 2,
  `got ${countLines(telemetryFile)}`,
);
if (existsSync(telemetryFile)) {
  const bare = JSON.parse(readFileSync(telemetryFile, "utf8").trim().split("\n").at(-1));
  check("telemetry bare MCP tool name kept", bare.tool === "memory_search", bare.tool);
  check("telemetry bare MCP record is content-free", !JSON.stringify(bare).includes("SECRET"));
}

await telemetry({
  tool: "search",
  sessionID: "ses_telemetry",
  input: { query: "SECRET_QUERY" },
  status: "completed",
  metadata: { server: "other-server" },
  result: { content: "ok" },
});
check(
  "telemetry skips a bare tool from a non-Ibis server",
  countLines(telemetryFile) === 2,
  `got ${countLines(telemetryFile)}`,
);

await telemetry({
  tool: "read",
  sessionID: "ses_telemetry",
  input: { filePath: "src/main.rs" },
  status: "completed",
  metadata: { server: "ibis" },
  result: { content: "ok" },
});
check(
  "telemetry skips a built-in tool even when metadata.server says ibis",
  countLines(telemetryFile) === 2,
  `got ${countLines(telemetryFile)}`,
);

await telemetry({
  tool: "ibis_memory_search",
  sessionID: "ses_telemetry",
  input: { query: "SECRET_QUERY" },
  status: "error",
  error: { message: "SECRET_ERROR" },
});
check("telemetry records errors", countLines(telemetryFile) === 3);
if (existsSync(telemetryFile)) {
  const last = readFileSync(telemetryFile, "utf8").trim().split("\n").at(-1);
  check("telemetry error record is content-free", !last.includes("SECRET"));
}

// The plugin runs inside the OpenCode server, which does not export the
// Windows LOCALAPPDATA variable; the record must still land in the per-user
// data dir (%USERPROFILE%\AppData\Local\ibis\opencode\events.jsonl), not tmp.
if (process.platform === "win32") {
  const profile = join(root, "userprofile");
  mkdirSync(profile, { recursive: true });
  const saved = { local: process.env.LOCALAPPDATA, profile: process.env.USERPROFILE };
  delete process.env.LOCALAPPDATA;
  process.env.USERPROFILE = profile;
  try {
    await telemetry({
      tool: "memory_add",
      sessionID: "ses_no_localappdata",
      input: { title: "PROFILE_ONLY" },
      status: "completed",
      metadata: { server: "ibis" },
      result: { content: "ok" },
    });
    const expected = join(profile, "AppData", "Local", "ibis", "opencode", "events.jsonl");
    check(
      "telemetry falls back to %USERPROFILE%\\AppData\\Local without LOCALAPPDATA",
      existsSync(expected),
      expected,
    );
  } finally {
    if (saved.local === undefined) {
      delete process.env.LOCALAPPDATA;
    } else {
      process.env.LOCALAPPDATA = saved.local;
    }
    process.env.USERPROFILE = saved.profile;
  }
}

// ---------------------------------------------------------------------------
// 7. Fail open: broken CLI, throwing session.get.
// ---------------------------------------------------------------------------

process.env.IBIS_BIN = join(root, "does-not-exist.exe");
sessionGetThrows = true;
const failSystem = [];
let threw = false;
try {
  await hooks.get("session:context")({
    sessionID: "ses_fail",
    system: failSystem,
    messages: [],
    options: {},
  });
} catch {
  threw = true;
}
check("recall fails open", !threw);
check("recall leaves the system prompt unchanged", failSystem.length === 0);

let compactionThrew = false;
try {
  await hooks.get("session:compaction")({
    sessionID: "ses_fail",
    system: [],
    messages: [],
    options: {},
  });
} catch {
  compactionThrew = true;
}
check("compaction fails open", !compactionThrew);

// ---------------------------------------------------------------------------

console.log("");
console.log(failures === 0 ? "SMOKE PASS" : `SMOKE FAIL (${failures})`);
process.exitCode = failures === 0 ? 0 : 1;
