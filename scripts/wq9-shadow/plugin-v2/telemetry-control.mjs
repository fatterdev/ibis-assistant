// Negative control for the telemetry fix: run the SAME live probe against the
// pre-fix filter (prefix-only `isIbisToolName(tool)`) and show that the bare
// MCP tool names the real server announces were dropped.
import { registerHooks } from "node:module";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync, readFileSync as read } from "node:fs";
import { tmpdir } from "node:os";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));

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

// Rebuild the pre-fix module from the current index.js: only the telemetry
// predicate differs.
const source = read(join(here, "index.js"), "utf8");
const prefixOnly = source.replace(
  "if (!isIbisTelemetryEvent(event)) {",
  "if (!isIbisToolName(tool)) {",
);
if (prefixOnly === source) {
  console.error("could not build the pre-fix variant (predicate call not found)");
  process.exit(2);
}
const variant = join(here, ".index-prefix-only.mjs");
writeFileSync(variant, prefixOnly, "utf8");

const root = mkdtempSync(join(tmpdir(), "ibis-telemetry-control-"));
const stubDir = join(root, "stub");
const localAppData = join(root, "localappdata");
mkdirSync(stubDir, { recursive: true });
mkdirSync(localAppData, { recursive: true });
writeFileSync(join(stubDir, "stub.mjs"), "process.exit(0);\n", "utf8");
writeFileSync(join(stubDir, "ibis.cmd"), `@echo off\r\nnode "${join(stubDir, "stub.mjs")}" %*\r\n`, "utf8");
process.env.IBIS_BIN = join(stubDir, "ibis.cmd");
process.env.LOCALAPPDATA = localAppData;
process.env.IBIS_OPENCODE_TELEMETRY = "1";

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
await post({ jsonrpc: "2.0", id: 1, method: "initialize", params: { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "control", version: "1" } } });
await post({ jsonrpc: "2.0", method: "notifications/initialized" });
const names = (await post({ jsonrpc: "2.0", id: 2, method: "tools/list", params: {} })).result.tools.map((t) => t.name);

const { default: plugin } = await import(`file://${variant}`);
const hooks = new Map();
await plugin.setup({
  tool: { hook: (name, cb) => hooks.set(`tool:${name}`, cb) },
  session: { hook: (name, cb) => hooks.set(`session:${name}`, cb) },
});
const telemetry = hooks.get("tool:execute.after");
for (const name of names) {
  await telemetry({
    tool: name,
    sessionID: "ses_control",
    input: { probe: name },
    status: "completed",
    metadata: { server: "ibis" },
    result: { content: [{ type: "text", text: "x" }] },
  });
}
// Plus one prefixed call, which the old filter did accept.
await telemetry({ tool: "ibis_memory_search", sessionID: "ses_control", input: {}, status: "completed", result: { content: "x" } });

const events = join(localAppData, "ibis", "opencode", "events.jsonl");
const recorded = existsSync(events) ? readFileSync(events, "utf8").trim().split("\n").filter(Boolean).length : 0;
console.log(`server announced ${names.length} bare MCP tool names`);
console.log(`pre-fix filter recorded ${recorded} of ${names.length + 1} calls (expect 1 = the prefixed one)`);
const ok = recorded === 1;
console.log(ok ? "CONFIRMED: the pre-fix filter dropped every bare Ibis MCP call" : "UNEXPECTED: pre-fix filter recorded more than the prefixed call");
process.exit(ok ? 0 : 1);
