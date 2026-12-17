// Live telemetry probe: drive the real plugin's `tool:execute.after` hook with
// the tool names a real Ibis MCP server announces, and check which land in
// events.jsonl. This exercises the fixed `recordTelemetry` against the actual
// registry (48 tools announced by an unconfigured store) rather than a guess.
//
//   node scripts/wq9-shadow/plugin-v2/telemetry-live.mjs [--url http://127.0.0.1:3034/mcp]
//
// It never writes to the shadow store: the plugin CLI is faked, the MCP server
// is read-only (tools/list), and LOCALAPPDATA is redirected to a temp dir.
import { registerHooks } from "node:module";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

registerHooks({
  resolve(specifier, context, next) {
    if (specifier === "@opencode/plugin") {
      const source = "export const Plugin = { define: (plugin) => plugin };";
      return { url: `data:text/javascript,${encodeURIComponent(source)}`, shortCircuit: true };
    }
    return next(specifier, context);
  },
});

const urlArg = process.argv.indexOf("--url");
const url = urlArg >= 0 ? process.argv[urlArg + 1] : "http://127.0.0.1:3034/mcp";

const root = mkdtempSync(join(tmpdir(), "ibis-telemetry-live-"));
const stubDir = join(root, "stub");
const localAppData = join(root, "localappdata");
mkdirSync(stubDir, { recursive: true });
mkdirSync(localAppData, { recursive: true });

const stubScript = join(stubDir, "stub.mjs");
writeFileSync(stubScript, "process.exit(0);\n", "utf8");
writeFileSync(join(stubDir, "ibis.cmd"), `@echo off\r\nnode "${stubScript}" %*\r\n`, "utf8");

process.env.IBIS_BIN = join(stubDir, "ibis.cmd");
process.env.LOCALAPPDATA = localAppData;
process.env.IBIS_OPENCODE_TELEMETRY = "1";

// --- ask the real server which tools it announces -------------------------
let sid = "";
async function post(msg) {
  const headers = { "Content-Type": "application/json", Accept: "application/json, text/event-stream" };
  if (sid) headers["Mcp-Session-Id"] = sid;
  const res = await fetch(url, { method: "POST", headers, body: JSON.stringify(msg) });
  const s = res.headers.get("mcp-session-id");
  if (s) sid = s;
  const text = await res.text();
  let body = null;
  for (const line of text.split(/\r?\n/)) {
    if (line.startsWith("data:")) {
      try {
        body = JSON.parse(line.slice(5).trim());
      } catch {}
    }
  }
  if (!body && text.trim().startsWith("{")) body = JSON.parse(text);
  return body;
}
const init = await post({
  jsonrpc: "2.0",
  id: 1,
  method: "initialize",
  params: { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "telemetry-live", version: "1" } },
});
if (!init || !init.result) {
  console.error(`cannot initialize ${url}: ${JSON.stringify(init)}`);
  process.exit(2);
}
await post({ jsonrpc: "2.0", method: "notifications/initialized" });
const tools = (await post({ jsonrpc: "2.0", id: 2, method: "tools/list", params: {} })).result.tools;
const names = tools.map((t) => t.name).sort();
console.log(`server ${url}: ${names.length} tools (protocol ${init.result.protocolVersion})`);

// --- load the plugin with the pinned env overridden ------------------------
const { default: plugin } = await import("./index.js");
const hooks = new Map();
await plugin.setup({
  tool: { hook: (name, cb) => hooks.set(`tool:${name}`, cb) },
  session: { hook: (name, cb) => hooks.set(`session:${name}`, cb) },
});
const telemetry = hooks.get("tool:execute.after");
if (typeof telemetry !== "function") {
  console.error("tool:execute.after hook not registered");
  process.exit(1);
}

const events = join(localAppData, "ibis", "opencode", "events.jsonl");
const count = () => (existsSync(events) ? readFileSync(events, "utf8").trim().split("\n").filter(Boolean).length : 0);

let failures = 0;
const check = (name, ok, detail) => {
  console.log(`${ok ? "PASS" : "FAIL"} ${name}${detail === undefined ? "" : ` -> ${detail}`}`);
  if (!ok) failures += 1;
};

// 1. Every announced tool, reported the way the host reports an MCP call
//    (bare name + metadata.server), must be recorded.
const before = count();
for (const name of names) {
  await telemetry({
    tool: name,
    sessionID: "ses_telemetry_live",
    input: { probe: name },
    status: "completed",
    metadata: { server: "ibis" },
    result: { content: [{ type: "text", text: "x".repeat(name.length) }] },
  });
}
const recorded = count() - before;
check(
  "every announced Ibis MCP tool is recorded (bare name + metadata.server)",
  recorded === names.length,
  `${recorded}/${names.length}`,
);

// 2. Same calls before the fix (bare name, no recognised prefix) were dropped;
//    assert the records carry the bare name and stay content-free.
const lines = readFileSync(events, "utf8").trim().split("\n").slice(before).map((l) => JSON.parse(l));
check("records keep the bare MCP tool name", lines[0] && lines[0].tool === names[0], lines[0] && lines[0].tool);
check(
  "records stay content-free (keys only)",
  lines.every((r) => JSON.stringify(Object.keys(r).sort()) === JSON.stringify(["args_hash", "output_chars", "sessionID", "title", "tool", "ts"])),
);
check("no raw probe payload leaked", !readFileSync(events, "utf8").includes("probe"));

// 3. Non-Ibis traffic is still skipped.
const mid = count();
for (const [tool, server] of [["read", "ibis"], ["search", "other"], ["bash", "opencode"]]) {
  await telemetry({ tool, sessionID: "ses_telemetry_live", input: {}, status: "completed", metadata: { server }, result: { content: "ok" } });
}
check("non-Ibis tools are skipped", count() === mid, `grew by ${count() - mid}`);

console.log(`\nchecked ${names.length} announced tools; ${count()} telemetry records total`);
process.exit(failures === 0 ? 0 : 1);
