// Live F10 check: with LOCALAPPDATA unset (as inside the OpenCode server),
// the plugin's telemetry must land in %USERPROFILE%\AppData\Local\ibis\opencode
// \events.jsonl for calls made against a real Ibis MCP server.
import { registerHooks } from "node:module";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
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

const url = process.argv.includes("--url") ? process.argv[process.argv.indexOf("--url") + 1] : "http://127.0.0.1:3034/mcp";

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
await post({ jsonrpc: "2.0", id: 1, method: "initialize", params: { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "f10-live", version: "1" } } });
await post({ jsonrpc: "2.0", method: "notifications/initialized" });
const tools = (await post({ jsonrpc: "2.0", id: 2, method: "tools/list", params: {} })).result.tools.map((t) => t.name);

// Fake CLI so the plugin needs no real shadow binary.
const root = mkdtempSync(join(tmpdir(), "ibis-f10-"));
mkdirSync(root, { recursive: true });
writeFileSync(join(root, "stub.mjs"), "process.exit(0);\n", "utf8");
writeFileSync(join(root, "ibis.cmd"), `@echo off\r\nnode "${join(root, "stub.mjs")}" %*\r\n`, "utf8");
process.env.IBIS_BIN = join(root, "ibis.cmd");
process.env.IBIS_OPENCODE_TELEMETRY = "1";

// Exactly the server environment: no LOCALAPPDATA at all.
const profile = String(process.env.USERPROFILE || homedir());
delete process.env.LOCALAPPDATA;
const { default: plugin } = await import("./index.js");
const hooks = new Map();
await plugin.setup({
  tool: { hook: (name, cb) => hooks.set(`tool:${name}`, cb) },
  session: { hook: (name, cb) => hooks.set(`session:${name}`, cb) },
});

const expected = join(profile, "AppData", "Local", "ibis", "opencode", "events.jsonl");
const before = existsSync(expected) ? readFileSync(expected, "utf8").trim().split("\n").filter(Boolean).length : 0;
const telemetry = hooks.get("tool:execute.after");
for (const name of tools.slice(0, 5)) {
  await telemetry({
    tool: name,
    sessionID: "ses_f10_live",
    input: { probe: "f10" },
    status: "completed",
    metadata: { server: "ibis" },
    result: { content: [{ type: "text", text: "ok" }] },
  });
}
const after = existsSync(expected) ? readFileSync(expected, "utf8").trim().split("\n").filter(Boolean).length : 0;
console.log(`LOCALAPPDATA unset; USERPROFILE=${profile}`);
console.log(`expected file: ${expected}`);
console.log(`records before=${before} after=${after} (calls=${Math.min(5, tools.length)})`);
const ok = existsSync(expected) && after - before === Math.min(5, tools.length);
console.log(ok ? "PASS: telemetry landed in the per-user data dir" : "FAIL: records did not land where expected");
process.exit(ok ? 0 : 1);
