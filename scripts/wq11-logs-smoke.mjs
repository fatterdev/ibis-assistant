#!/usr/bin/env node
// WQ-11 T2.4 smoke - read-only log-source MCP resources on a running daemon.
//
//   node scripts/wq11-logs-smoke.mjs [http://127.0.0.1:3055/mcp]
//
// Checks:
//   1. resources/list advertises ibis://logs/sources and the {id} template.
//   2. resources/read ibis://logs/sources returns the 4 auto / 1 review shape
//      (or the post-review 4 auto / 1 manual shape).
//   3. resources/read ibis://logs/sources/{id} returns source + files.
//   4. Neither payload contains raw log content (a known fixture line).
//
// Exit code 0 = all checks green; 1 = at least one check failed.

const url = process.argv[2] || "http://127.0.0.1:3055/mcp";

class McpClient {
  constructor(endpoint) {
    this.url = endpoint;
    this.sessionId = "";
    this.protocolVersion = "2025-06-18";
    this.nextId = 1;
  }

  async post(message, timeoutMs = 30000) {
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
    if (response.status === 202 || response.status === 204) {
      return { status: response.status, body: null };
    }
    const text = await response.text();
    let body = null;
    if (contentType.includes("text/event-stream")) {
      for (const line of text.split(/\r?\n/)) {
        if (line.startsWith("data:")) {
          const payload = line.slice(5).trim();
          if (payload && payload !== "[DONE]") {
            try {
              body = JSON.parse(payload);
            } catch {
              // keep the last parseable event
            }
          }
        }
      }
    } else if (text) {
      try {
        body = JSON.parse(text);
      } catch {
        body = { raw: text };
      }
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
        clientInfo: { name: "wq11-logs-smoke", version: "1.0.0" },
      },
    });
    if (init.status >= 400 || !init.body || init.body.error) {
      throw new Error(`initialize failed: HTTP ${init.status} ${JSON.stringify(init.body)}`);
    }
    if (init.body.result && init.body.result.protocolVersion) {
      this.protocolVersion = init.body.result.protocolVersion;
    }
    await this.post({ jsonrpc: "2.0", method: "notifications/initialized" }, 5000);
    return init.body.result;
  }

  async request(method, params = {}) {
    const res = await this.post({ jsonrpc: "2.0", id: this.nextId++, method, params });
    if (res.status >= 400 || !res.body) {
      throw new Error(`${method} transport error: HTTP ${res.status} ${JSON.stringify(res.body)}`);
    }
    if (res.body.error) {
      throw new Error(`${method} rpc error: ${JSON.stringify(res.body.error)}`);
    }
    return res.body.result;
  }
}

function contentText(result) {
  const contents = result && Array.isArray(result.contents) ? result.contents : [];
  return contents.map((entry) => entry.text || "").join("\n");
}

const results = [];
function check(name, ok, detail = "") {
  results.push({ name, ok, detail });
  console.log(`${ok ? "PASS" : "FAIL"}  ${name}${detail ? ` - ${detail}` : ""}`);
}

const client = new McpClient(url);
await client.initialize();

const list = await client.request("resources/list", {});
const resources = (list.resources || []).map((entry) => entry.uri);
const templateList = await client.request("resources/templates/list", {});
const templates = (templateList.resourceTemplates || []).map((entry) => entry.uriTemplate);
check("resources/list advertises ibis://logs/sources", resources.includes("ibis://logs/sources"));
check(
  "resources/templates/list advertises the log-source detail template",
  templates.includes("ibis://logs/sources/{id}"),
);

const collection = await client.request("resources/read", { uri: "ibis://logs/sources" });
const collectionText = contentText(collection);
const collectionJson = JSON.parse(collectionText);
const sources = collectionJson.sources || [];
check("collection payload has 5 sources", sources.length === 5, `got ${sources.length}`);
check(
  "collection counts are 4 auto + 1 review/manual",
  collectionJson.counts.auto === 4 &&
    collectionJson.counts.review + collectionJson.counts.manual === 1,
  JSON.stringify(collectionJson.counts),
);

const legacy = sources.find((source) => source.project === "legacy" && source.pattern === "app");
check("legacy/app is present", Boolean(legacy));
if (legacy) {
  const detail = await client.request("resources/read", {
    uri: `ibis://logs/sources/${legacy.id}`,
  });
  const detailJson = JSON.parse(contentText(detail));
  check("detail payload carries source + files", Boolean(detailJson.source) && Array.isArray(detailJson.files));
  check(
    "detail source matches the collection id",
    detailJson.source && detailJson.source.id === legacy.id,
  );
}

const rawMarker = "Payment authorization failed";
check(
  "collection payload has no raw log content",
  !collectionText.includes(rawMarker),
);
if (legacy) {
  const detail = await client.request("resources/read", {
    uri: `ibis://logs/sources/${legacy.id}`,
  });
  const detailText = contentText(detail);
  check("detail payload has no raw log content", !detailText.includes(rawMarker));
}

const failed = results.filter((entry) => !entry.ok);
console.log("");
console.log(`${results.length - failed.length}/${results.length} checks green`);
process.exit(failed.length === 0 ? 0 : 1);
