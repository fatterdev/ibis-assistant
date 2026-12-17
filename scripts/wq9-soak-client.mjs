#!/usr/bin/env node
/**
 * WQ-9 T5.3 — soak client for the Ibis Streamable HTTP MCP endpoint.
 *
 * Drives `memory_search` (access path) or `memory_add` (seed path) over raw
 * JSON-RPC. It is deliberately dependency-free (Node 20+ `fetch`) and does not
 * import the Ibis crates. The PowerShell orchestrator (`wq9-soak.ps1`) owns the
 * daemon lifecycle; this file only generates load and reports latencies.
 *
 *   node scripts/wq9-soak-client.mjs --dry-run
 *   node scripts/wq9-soak-client.mjs --url http://127.0.0.1:3032/mcp \
 *     --mode search --qps 100 --duration 1000 --concurrency 20 \
 *     --out C:\...\soak-search.json
 *
 * The client is intentionally not run by the weekly shadow review: a 100k
 * access soak competes with the A/B gates and must be scheduled separately.
 */

import { writeFileSync } from "node:fs";

function parseArgs(argv) {
  const args = {
    url: "http://127.0.0.1:3032/mcp",
    mode: "search",
    qps: 100,
    duration: 0,
    total: 0,
    concurrency: 20,
    limit: 10,
    project: "ibis",
    out: "",
    dryRun: false,
  };
  for (let i = 0; i < argv.length; i++) {
    const key = argv[i];
    const value = argv[i + 1];
    switch (key) {
      case "--url": args.url = value; i++; break;
      case "--mode": args.mode = value; i++; break;
      case "--qps": args.qps = Number(value); i++; break;
      case "--duration": args.duration = Number(value); i++; break;
      case "--total": args.total = Number(value); i++; break;
      case "--concurrency": args.concurrency = Number(value); i++; break;
      case "--limit": args.limit = Number(value); i++; break;
      case "--project": args.project = value; i++; break;
      case "--out": args.out = value; i++; break;
      case "--dry-run": args.dryRun = true; break;
      case "--help":
        printHelp();
        process.exit(0);
        break;
      default:
        throw new Error(`unknown argument: ${key}`);
    }
  }
  if (!["search", "seed"].includes(args.mode)) throw new Error("--mode must be search|seed");
  if (!Number.isFinite(args.qps) || args.qps <= 0) throw new Error("--qps must be > 0");
  if (!Number.isFinite(args.concurrency) || args.concurrency <= 0) throw new Error("--concurrency must be > 0");
  if (!args.total) {
    if (args.duration > 0) args.total = Math.round(args.qps * args.duration);
    else args.total = args.mode === "search" ? 100000 : 10000;
  }
  if (!args.duration) args.duration = args.total / args.qps;
  return args;
}

function printHelp() {
  console.log(`wq9 soak client

  --url <url>          MCP endpoint (default http://127.0.0.1:3032/mcp)
  --mode <search|seed>  search = access path, seed = memory_add
  --qps <n>            target requests per second (default 100)
  --duration <secs>    run duration; --total overrides the count
  --total <n>          total requests (default 100000 search / 10000 seed)
  --concurrency <n>    concurrent MCP sessions (default 20)
  --limit <n>          memory_search limit (default 10)
  --project <name>     project for memory_add (default ibis)
  --out <path>         write the JSON report
  --dry-run            print the plan only
`);
}

const SEARCH_QUERIES = [
  "memory dynamics enforce order",
  "shadow store isolation",
  "A1 retrieval gate",
  "MCP surface additive contract",
  "dynamics eval amnesia regret token savings",
  "decay sweep pinned slow floor",
  "payload budget session context",
  "OpenCode plugin recall fail open",
  "SurrealDB live test port",
  "no push one commit per task",
  "promotion by invariance",
  "glial trace synapse decay",
  "access buffer flush",
  "surprise momentum threshold",
  "memory tier fast medium slow",
  "structural invalidation anchor hash",
  "reflection queue cooldown",
  "export import dynamics",
  "discovery fixture 63 tools",
  "shadow review exit criteria",
];

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function percentile(sorted, p) {
  if (!sorted.length) return 0;
  const idx = Math.min(sorted.length - 1, Math.max(0, Math.ceil(p * sorted.length) - 1));
  return sorted[idx];
}

function parseSse(text) {
  const messages = [];
  for (const line of text.split(/\r?\n/)) {
    if (!line.startsWith("data:")) continue;
    const data = line.slice(5).trim();
    if (!data) continue;
    try {
      messages.push(JSON.parse(data));
    } catch {
      // Ignore keep-alive / partial frames.
    }
  }
  return messages;
}

class McpClient {
  constructor(url) {
    this.url = url;
    this.sessionId = "";
    this.protocolVersion = "2026-07-28";
    this.nextId = 1;
  }

  async post(message, timeoutMs = 15000) {
    const headers = {
      "Content-Type": "application/json",
      Accept: "application/json, text/event-stream",
    };
    if (this.sessionId) headers["Mcp-Session-Id"] = this.sessionId;
    if (this.protocolVersion) headers["MCP-Protocol-Version"] = this.protocolVersion;
    const response = await fetch(this.url, {
      method: "POST",
      headers,
      body: JSON.stringify(message),
      signal: AbortSignal.timeout(timeoutMs),
    });
    const sid = response.headers.get("mcp-session-id");
    if (sid) this.sessionId = sid;
    const contentType = (response.headers.get("content-type") || "").toLowerCase();
    let body = null;
    if (response.status === 202 || response.status === 204) {
      body = null;
    } else if (contentType.includes("text/event-stream")) {
      const text = await response.text();
      const messages = parseSse(text);
      body = messages.find((m) => m.id === message.id) || messages[messages.length - 1] || null;
    } else {
      const text = await response.text();
      body = text ? JSON.parse(text) : null;
    }
    return { status: response.status, body };
  }

  async initialize() {
    const init = await this.post({
      jsonrpc: "2.0",
      id: this.nextId++,
      method: "initialize",
      params: {
        protocolVersion: this.protocolVersion,
        capabilities: {},
        clientInfo: { name: "wq9-soak", version: "1.0.0" },
      },
    });
    if (init.status >= 400 || !init.body || init.body.error) {
      throw new Error(`initialize failed: HTTP ${init.status} ${JSON.stringify(init.body)}`);
    }
    const negotiated = init.body.result && init.body.result.protocolVersion;
    if (negotiated) this.protocolVersion = negotiated;
    await this.post({ jsonrpc: "2.0", method: "notifications/initialized" }, 5000);
  }

  async callTool(name, args) {
    const response = await this.post({
      jsonrpc: "2.0",
      id: this.nextId++,
      method: "tools/call",
      params: { name, arguments: args },
    });
    if (response.status >= 400) {
      throw new Error(`HTTP ${response.status}`);
    }
    if (!response.body) throw new Error("empty response");
    if (response.body.error) {
      throw new Error(`${response.body.error.code}: ${response.body.error.message}`);
    }
    const result = response.body.result;
    if (result && result.isError) {
      const text = Array.isArray(result.content)
        ? result.content.map((part) => part.text || "").join(" ")
        : "";
      throw new Error(`tool ${name} returned isError: ${text.slice(0, 200)}`);
    }
    return result;
  }
}

async function main() {
  const args = parseArgs(process.argv.slice(2));
  console.log(
    `wq9 soak: mode=${args.mode} url=${args.url} qps=${args.qps} total=${args.total} ` +
      `concurrency=${args.concurrency} duration=${args.duration}s`,
  );
  if (args.dryRun) {
    console.log("dry run: no requests sent.");
    if (args.out) {
      writeFileSync(
        args.out,
        JSON.stringify({ dryRun: true, ...args }, null, 2) + "\n",
        "utf8",
      );
      console.log(`plan written: ${args.out}`);
    }
    return;
  }

  const clients = [];
  for (let i = 0; i < args.concurrency; i++) {
    const client = new McpClient(args.url);
    await client.initialize();
    clients.push(client);
  }
  console.log(`initialized ${clients.length} MCP session(s)`);

  const startedAt = new Date();
  const started = performance.now();
  const latencies = [];
  const errors = [];
  const statusCounts = {};
  let next = 0;

  async function worker(client) {
    while (true) {
      const index = next++;
      if (index >= args.total) return;
      const target = started + (index * 1000) / args.qps;
      const wait = target - performance.now();
      if (wait > 0) await sleep(wait);
      const t0 = performance.now();
      try {
        if (args.mode === "search") {
          const query = SEARCH_QUERIES[index % SEARCH_QUERIES.length];
          await client.callTool("memory_search", {
            project_name: args.project,
            query,
            limit: args.limit,
            session_id: `soak-${index % 1000}`,
          });
        } else {
          await client.callTool("memory_add", {
            project_name: args.project,
            kind: "fact",
            title: `soak memory ${index}`,
            content: `Soak memory ${index}: synthetic durable fact for the WQ-9 100k access run. Subsystem ${index % 10}.`,
            visibility: "team",
            confidence: 0.8,
          });
        }
        latencies.push(performance.now() - t0);
      } catch (error) {
        const message = String(error && error.message ? error.message : error);
        errors.push(message);
        statusCounts[message] = (statusCounts[message] || 0) + 1;
      }
    }
  }

  await Promise.all(clients.map((client) => worker(client)));
  const elapsedMs = performance.now() - started;
  const sorted = latencies.slice().sort((a, b) => a - b);
  const report = {
    mode: args.mode,
    url: args.url,
    qps: args.qps,
    requested: args.total,
    completed: latencies.length,
    errors: errors.length,
    errorSamples: Object.entries(statusCounts).slice(0, 10),
    concurrency: args.concurrency,
    startedAt: startedAt.toISOString(),
    elapsedMs: Math.round(elapsedMs),
    effectiveQps: Number((latencies.length / (elapsedMs / 1000)).toFixed(2)),
    latencyMs: {
      p50: Number(percentile(sorted, 0.5).toFixed(2)),
      p95: Number(percentile(sorted, 0.95).toFixed(2)),
      p99: Number(percentile(sorted, 0.99).toFixed(2)),
      max: Number((sorted[sorted.length - 1] || 0).toFixed(2)),
    },
  };
  console.log(JSON.stringify(report, null, 2));
  if (args.out) {
    writeFileSync(args.out, JSON.stringify(report, null, 2) + "\n", "utf8");
    console.log(`report written: ${args.out}`);
  }
  if (errors.length > 0) process.exitCode = 2;
}

main().catch((error) => {
  console.error(`wq9 soak failed: ${error && error.stack ? error.stack : error}`);
  process.exit(1);
});
