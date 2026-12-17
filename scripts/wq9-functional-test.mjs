#!/usr/bin/env node
/**
 * WQ-9 functional test harness (direct surfaces).
 *
 * Drives the isolated test store (default 3034/18014) over the Streamable HTTP
 * MCP endpoint and the CLI, and writes one evidence record per step to a JSONL
 * file so the evidence doc quotes real output only.
 *
 *   node scripts/wq9-functional-test.mjs --stage add
 *   node scripts/wq9-functional-test.mjs --stage read
 *   node scripts/wq9-functional-test.mjs --stage session
 *   node scripts/wq9-functional-test.mjs --stage review
 *   node scripts/wq9-functional-test.mjs --stage export
 *   node scripts/wq9-functional-test.mjs --stage structural
 *   node scripts/wq9-functional-test.mjs --stage decay
 *   node scripts/wq9-functional-test.mjs --stage all
 *
 * Field names follow the real registry (`crates/ibis-server/src/registry.rs`):
 * memory_add takes `source_hash` / `source_path` / `source_refs` / `tier` /
 * `pin` / `decay_rate` / `details`; memory_export returns `{count, items}`;
 * memory_import takes `items_json`. The decay sweep is a server-owned daily
 * pass, not a CLI command, so this harness seeds and observes it.
 *
 * The harness refuses a non-test endpoint; it never touches the shadow store
 * (3031) or the personal store.
 */

import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { appendFileSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import path from "node:path";

const TEST_ROOT =
  process.env.IBIS_TEST_ROOT || "C:\\Users\\fabio\\.local\\share\\opencode\\ibis-test-wq9";
const BIN = path.join(TEST_ROOT, "bin", "ibis.exe");
const REPO = path.join(TEST_ROOT, "ibis-test");
const URL_MCP = process.env.IBIS_TEST_MCP_URL || "http://127.0.0.1:3034/mcp";
const PROJECT = "ibis-test";
const EVIDENCE = path.join(TEST_ROOT, "evidence", "functional-direct.jsonl");

if (!URL_MCP.includes(":3034")) {
  throw new Error(`refusing a non-test endpoint: ${URL_MCP}`);
}

mkdirSync(path.dirname(EVIDENCE), { recursive: true });

let stepIndex = 0;
function record(step, ok, detail, extra = {}) {
  stepIndex += 1;
  const rec = { n: stepIndex, ts: new Date().toISOString(), step, ok, detail, ...extra };
  appendFileSync(EVIDENCE, `${JSON.stringify(rec)}\n`);
  console.log(`${ok ? "PASS" : "FAIL"}  ${stepIndex}. ${step}${detail ? ` - ${detail}` : ""}`);
  return rec;
}

// ---------------------------------------------------------------------------
// MCP client (Streamable HTTP, dependency-free)
// ---------------------------------------------------------------------------
class McpClient {
  constructor(url) {
    this.url = url;
    this.sessionId = "";
    this.protocolVersion = "2025-06-18";
    this.nextId = 1;
  }

  async post(message, timeoutMs = 60000) {
    // The daemon is busy right after `ingest code` (batch embedding and the
    // post-ingest reconcile), so a fresh connection can be refused for a
    // moment. Retry network errors with a short backoff instead of failing
    // the whole stage; HTTP/JSON-RPC errors are returned, not retried.
    let lastError;
    for (let attempt = 0; attempt < 4; attempt += 1) {
      try {
        return await this.postOnce(message, timeoutMs);
      } catch (err) {
        lastError = err;
        if (attempt === 3) break;
        await new Promise((resolve) => setTimeout(resolve, 750 * (attempt + 1)));
      }
    }
    throw lastError;
  }

  async postOnce(message, timeoutMs = 60000) {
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
      return { status: response.status, body: null };
    }
    const text = await response.text();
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
        clientInfo: { name: "wq9-functional-test", version: "1.0.0" },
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

  async call(name, args = {}, timeoutMs = 60000) {
    const res = await this.post(
      { jsonrpc: "2.0", id: this.nextId++, method: "tools/call", params: { name, arguments: args } },
      timeoutMs,
    );
    if (res.status >= 400 || !res.body) {
      throw new Error(`${name} transport error: HTTP ${res.status} ${JSON.stringify(res.body)}`);
    }
    if (res.body.error) {
      throw new Error(`${name} rpc error: ${JSON.stringify(res.body.error)}`);
    }
    const result = res.body.result || {};
    const text = Array.isArray(result.content)
      ? result.content
          .filter((c) => c && c.type === "text")
          .map((c) => c.text)
          .join("\n")
      : "";
    let json = null;
    try {
      json = text ? JSON.parse(text) : null;
    } catch {
      json = null;
    }
    return { isError: Boolean(result.isError), text, json, raw: result };
  }

  async listTools() {
    const res = await this.post({ jsonrpc: "2.0", id: this.nextId++, method: "tools/list", params: {} });
    return res.body && res.body.result ? res.body.result.tools : [];
  }

  /// Opens a fresh MCP session. The CLI `ingest code` path talks to the same
  /// endpoint and its session teardown can leave this client's session dead
  /// after a long call; re-initializing is cheaper than guessing.
  async reinitialize() {
    this.sessionId = "";
    this.nextId = 1;
    return this.initialize();
  }
}

// ---------------------------------------------------------------------------
// CLI helper
// ---------------------------------------------------------------------------
function cli(args, { stdin, timeoutMs = 180000 } = {}) {
  const env = {
    ...process.env,
    IBIS_DATA_DIR: TEST_ROOT,
    IBIS_MCP_URL: URL_MCP,
    RUNTIME_MODE: "plugin",
    SURREAL_URL: "ws://127.0.0.1:18014/rpc",
  };
  const res = spawnSync(BIN, args, {
    cwd: REPO,
    env,
    input: stdin,
    encoding: "utf8",
    timeout: timeoutMs,
    windowsHide: true,
  });
  return { code: res.status, stdout: res.stdout || "", stderr: res.stderr || "" };
}

/** The last record id inside `memory:<mem_xxx>`; used for substring matching. */
function idTail(id) {
  return String(id || "")
    .replace(/[^\w]/g, "")
    .slice(-12);
}

function listOf(json) {
  if (!json) return [];
  if (Array.isArray(json)) return json;
  for (const key of ["items", "memories", "results", "hits", "rows"]) {
    if (Array.isArray(json[key])) return json[key];
  }
  return [];
}

// ---------------------------------------------------------------------------
// Stage: add — six kinds with details / tier / pin / decay_rate
// ---------------------------------------------------------------------------
const MEMORIES = [
  {
    key: "rule",
    args: {
      project_name: PROJECT,
      kind: "rule",
      title: "Prefer explicit git add paths",
      content:
        "Stage explicit file paths in every commit. A blanket `git add -A` hides generated files and unrelated edits in the same tree.",
      confidence: 0.95,
      visibility: "team",
      details: JSON.stringify({
        enforcement: "review the staged path list before every commit",
        evidence: "day-run 2026-11-25 policy",
      }),
      // No explicit tier: rules are slow invariants and reject an override.
    },
  },
  {
    key: "constraint",
    args: {
      project_name: PROJECT,
      kind: "constraint",
      title: "The shadow store is read-only during the window",
      content:
        "Mutating the 2-week shadow store invalidates the window evidence. Every test writes to the isolated test store on 3034/18014 instead.",
      confidence: 0.92,
      visibility: "team",
      details: JSON.stringify({
        applies_to: ["shadow store", "functional tests"],
        evidence: "shadow-plan 2.1",
      }),
    },
  },
  {
    key: "decision",
    args: {
      project_name: PROJECT,
      kind: "decision",
      title: "Session context carries a bounded recall block",
      content:
        "`memory session --format text` emits at most 2400 characters and 5 items, prioritising rules, then recent failures, then working state.",
      confidence: 0.9,
      visibility: "team",
      details: JSON.stringify({
        scope: "recall injection",
        alternatives: ["full context dump", "fixed top-10"],
        tradeoffs: "less recall, bounded prompt and latency",
      }),
    },
  },
  {
    key: "fix",
    args: {
      project_name: PROJECT,
      kind: "fix",
      title: "Remove the repo-edge write hotspot",
      content:
        "The has_memory.in materialization rewrote one repo row per link. Removing the repo-side materialization removed the write conflict (10k seed, 0 errors).",
      confidence: 0.88,
      visibility: "team",
      details: JSON.stringify({
        root_cause: "REFERENCE MATERIALIZE INTO repo.has_memory_edges",
        symptom: "failed transaction under 100 concurrent adds",
        remedy: "drop the repo-side materialization",
      }),
    },
  },
  {
    key: "gotcha",
    args: {
      project_name: PROJECT,
      kind: "gotcha",
      title: "sccache fails on long release paths",
      content:
        "On this machine a release build must disable RUSTC_WRAPPER: sccache aborts with `os error 206` on long Windows paths.",
      confidence: 0.85,
      visibility: "team",
      details: JSON.stringify({ evidence: "day-run 2026-11-25 build note" }),
    },
  },
  {
    key: "fact",
    args: {
      project_name: PROJECT,
      kind: "fact",
      title: "The shadow binary SHA is pinned",
      content: "The shadow daemon runs ibis 0.2.0 with SHA-256 82A7320E-FFD6BC.",
      confidence: 0.99,
      visibility: "team",
      tier: "fast",
      pin: false,
    },
  },
  {
    key: "pinned",
    args: {
      project_name: PROJECT,
      kind: "decision",
      title: "Pinned: enforce order is ingest, retrieval, promotion, decay",
      content:
        "Flip one subsystem at a time and observe 48-72h per step. This decision is pinned and must never be decayed or marked stale.",
      confidence: 0.97,
      visibility: "team",
      details: JSON.stringify({ scope: "enforce rollout", tradeoffs: "slower but safer" }),
      tier: "slow",
      pin: true,
    },
  },
];

async function stageAdd(client) {
  const ids = {};
  for (const mem of MEMORIES) {
    const res = await client.call("memory_add", mem.args);
    const id = res.json && res.json.id;
    ids[mem.key] = id || null;
    record(`memory_add ${mem.key}`, !res.isError && Boolean(id), id || res.text.slice(0, 200), {
      kind: mem.args.kind,
      tier: mem.args.tier,
      pin: mem.args.pin ?? null,
      decay_rate: mem.args.decay_rate ?? null,
    });
  }
  writeFileSync(path.join(TEST_ROOT, "evidence", "add-ids.json"), JSON.stringify(ids, null, 2));
  return ids;
}

function loadIds() {
  const p = path.join(TEST_ROOT, "evidence", "add-ids.json");
  return existsSync(p) ? JSON.parse(readFileSync(p, "utf8")) : {};
}

// ---------------------------------------------------------------------------
// Stage: read — search / list / expand and the additive fields
// ---------------------------------------------------------------------------
async function stageRead(client, ids) {
  const search = await client.call("memory_search", {
    query: "shadow store read-only bounded recall block write hotspot tier",
    project_name: PROJECT,
    limit: 10,
  });
  const hits = listOf(search.json);
  record("memory_search returns hits", !search.isError && hits.length >= 3, `${hits.length} hit(s)`, {
    topKeys: hits[0] ? Object.keys(hits[0]) : [],
  });

  const health = {
    memory_tier: hits.length > 0 && hits.every((h) => h.memory_tier !== undefined),
    dynamics: hits.length > 0 && hits.every((h) => h.dynamics !== undefined),
    // `structural_state` is an optional dynamics field: it is skipped when
    // empty (non-derived memories), so requiring it on every hit would be a
    // false failure. The structural stage asserts the positive case on a
    // derived row after a body change.
    structural_state_when_set: hits.every(
      (h) =>
        h.dynamics === undefined ||
        h.dynamics.structural_state === undefined ||
        typeof h.dynamics.structural_state === "string",
    ),
  };
  record(
    "memory_search carries memory_tier + dynamics (structural_state when set)",
    Object.values(health).every(Boolean),
    JSON.stringify(health),
    { sample: hits[0] },
  );

  const list = await client.call("memory_list", { project_name: PROJECT, limit: 100 });
  const listed = listOf(list.json);
  record("memory_list returns the seeded memories", !list.isError && listed.length >= 7, `${listed.length} row(s)`, {
    sample: listed[0],
  });

  const slowList = await client.call("memory_list", { project_name: PROJECT, limit: 100, tier: "slow" });
  const slowRows = listOf(slowList.json);
  record(
    "memory_list tier filter selects slow invariants",
    slowRows.length > 0 && slowRows.length < listed.length,
    `${slowRows.length} slow / ${listed.length} total`,
  );

  const expand = await client.call("memory_expand", { id: ids.rule, depth: 1 });
  const expanded = expand.json;
  record(
    "memory_expand returns the neighborhood",
    !expand.isError && expanded != null,
    "truncated=" + String(expanded && typeof expanded === "object" ? expanded.truncated : undefined),
    { keys: expanded && typeof expanded === "object" ? Object.keys(expanded) : typeof expanded, sample: expanded },
  );
  return { hits };
}

// ---------------------------------------------------------------------------
// Stage: session — bounded recall block and priority order
// ---------------------------------------------------------------------------
async function stageSession() {
  const out = cli([
    "memory",
    "session",
    "--format",
    "text",
    "--limit",
    "5",
    "--max-chars",
    "2400",
    "--workspace",
    REPO,
  ]);
  const text = out.stdout;
  const chars = Array.from(text).length;
  record("memory session --format text exits 0", out.code === 0, `exit=${out.code}`, {
    stderr: out.stderr.slice(0, 400),
  });
  record("recall block bounded by 2400 chars", chars > 0 && chars <= 2400, `${chars} chars`);
  // The text block is a bullet list of at most `--limit` items; rules come
  // first (docs/opencode_integration.md 4.1).
  const bullets = text.split(/\r?\n/).filter((line) => line.trim().startsWith("- ["));
  const kinds = bullets.map((line) => (line.match(/^- \[([a-z_]+)\]/) || [])[1]);
  record(
    "recall block lists <=5 items and starts with rules",
    bullets.length > 0 && bullets.length <= 5 && kinds[0] === "rule",
    `${bullets.length} item(s): ${kinds.join(",")}`,
  );

  const json = cli(["memory", "session", "--format", "json", "--workspace", REPO]);
  let payload = null;
  try {
    payload = JSON.parse(json.stdout);
  } catch {
    payload = null;
  }
  record("memory session --format json parses", Boolean(payload), payload ? Object.keys(payload).join(",") : "unparsed", {
    payload,
  });
  writeFileSync(path.join(TEST_ROOT, "evidence", "session-text.txt"), text);
  return { text, chars, payload };
}

// ---------------------------------------------------------------------------
// Stage: review — pending hidden, accept, promote, idempotence
// ---------------------------------------------------------------------------
async function stageReview(client) {
  const pending = await client.call("memory_add", {
    project_name: PROJECT,
    kind: "gotcha",
    title: "Pending review probe",
    content: "This memory is proposed by an agent and must stay hidden until a human accepts it.",
    confidence: 0.8,
    visibility: "team",
    details: JSON.stringify({ review: "pending", evidence: "review stage probe" }),
    tier: "medium",
  });
  const pendingId = pending.json && pending.json.id;
  record("memory_add with details.review=pending", !pending.isError && Boolean(pendingId), pendingId || "", {
    raw: pending.text.slice(0, 300),
  });

  const query = "pending review probe agent proposed hidden human accepts";
  const before = await client.call("memory_search", { query, project_name: PROJECT, limit: 20 });
  const leaked = listOf(before.json).some((h) => String(h.id).includes(idTail(pendingId)));
  record("default search hides the pending memory", !leaked, `${listOf(before.json).length} hit(s)`);

  const explicit = await client.call("memory_search", {
    query,
    project_name: PROJECT,
    limit: 20,
    review: "pending",
  });
  const inQueue = listOf(explicit.json).some((h) => String(h.id).includes(idTail(pendingId)));
  record("review=pending widens the search to the queue", inQueue, `${listOf(explicit.json).length} hit(s)`);

  const list = cli(["memory", "review", "list", "--project", PROJECT]);
  record("memory review list exits 0", list.code === 0, `exit=${list.code}`, {
    stdout: list.stdout.slice(0, 600),
  });
  record("memory review list contains the pending memory", list.stdout.includes(idTail(pendingId)), "");

  const accept = cli([
    "memory",
    "review",
    "accept",
    pendingId,
    "--note",
    "accepted by the functional test",
    "--evidence",
    "direct stage review",
  ]);
  record("memory review accept exits 0", accept.code === 0, `exit=${accept.code}`, {
    stdout: accept.stdout.slice(0, 400),
    stderr: accept.stderr.slice(0, 400),
  });

  const after = await client.call("memory_search", { query, project_name: PROJECT, limit: 20 });
  const visible = listOf(after.json).some((h) => String(h.id).includes(idTail(pendingId)));
  record("accepted memory becomes searchable", visible, `${listOf(after.json).length} hit(s)`);

  const promote1 = await client.call("memory_promote", {
    id: pendingId,
    confidence: 0.9,
    reason: "matched a repeated functional test failure",
    evidence: "direct stage review",
  });
  record("memory_promote with evidence", !promote1.isError, promote1.text.slice(0, 300));
  const promote2 = await client.call("memory_promote", {
    id: pendingId,
    confidence: 0.9,
    reason: "matched a repeated functional test failure",
    evidence: "direct stage review",
  });
  record("memory_promote is idempotent", !promote2.isError, promote2.text.slice(0, 300), {
    first: promote1.text.slice(0, 300),
    second: promote2.text.slice(0, 300),
  });
  return { pendingId };
}

// ---------------------------------------------------------------------------
// Stage: export — round-trip of dynamics fields
// ---------------------------------------------------------------------------
async function stageExport(client) {
  const dyn = await client.call("memory_export", {
    project_name: PROJECT,
    include_dynamics: true,
  });
  const items = listOf(dyn.json);
  record("memory_export include_dynamics", !dyn.isError && items.length > 0, `${items.length} item(s)`, {
    keys: dyn.json ? Object.keys(dyn.json) : [],
  });
  const withDyn = items.filter((m) => m.dynamics && Object.keys(m.dynamics).length > 0);
  record("export carries dynamics for seeded memories", withDyn.length > 0, `${withDyn.length} with dynamics`, {
    sampleFields: withDyn[0] ? Object.keys(withDyn[0].dynamics) : [],
  });

  const plain = await client.call("memory_export", { project_name: PROJECT, include_dynamics: false });
  const plainItems = listOf(plain.json);
  const stripped = plainItems.every((m) => !m.dynamics || Object.keys(m.dynamics).length === 0);
  record("include_dynamics=false strips the block (additive contract)", stripped, "", {
    firstWithBlock: plainItems.find((m) => m.dynamics && Object.keys(m.dynamics).length > 0) || null,
  });

  const batch = items.slice(0, 5);
  const imported = await client.call("memory_import", {
    project_name: `${PROJECT}-import`,
    items_json: JSON.stringify(batch),
    include_dynamics: true,
    on_conflict: "skip",
  });
  record("memory_import accepts the export batch", !imported.isError, imported.text.slice(0, 300), {
    result: imported.json,
  });
  const again = await client.call("memory_import", {
    project_name: `${PROJECT}-import`,
    items_json: JSON.stringify(batch),
    include_dynamics: true,
    on_conflict: "skip",
  });
  const second = again.json && (again.json.imported ?? again.json.imported_count);
  record("memory_import dedup is idempotent", !again.isError && Number(second) === 0, `second run imported=${String(second)}`, {
    first: imported.json,
    second: again.json,
  });

  const back = await client.call("memory_export", {
    project_name: `${PROJECT}-import`,
    include_dynamics: true,
  });
  const backItems = listOf(back.json);
  const byTitle = new Map(backItems.map((m) => [m.title, m]));
  const compared = batch.filter((m) => byTitle.has(m.title));
  const dynSame = compared.every((m) => {
    const other = byTitle.get(m.title);
    return JSON.stringify(m.dynamics) === JSON.stringify(other.dynamics);
  });
  record(
    "dynamics survive export -> import -> export",
    compared.length > 0 && dynSame,
    `${compared.length}/${batch.length} matched by title`,
    {
      pairs: compared.slice(0, 2).map((m) => ({
        title: m.title,
        before: m.dynamics,
        after: byTitle.get(m.title).dynamics,
      })),
    },
  );
  return { exported: items.length };
}

// ---------------------------------------------------------------------------
// Stage: structural — derived_from(source_file) + anchor invalidation
// ---------------------------------------------------------------------------
/**
 * Structural invalidation is anchored by `derived_from` edges to an indexed
 * `source_file:*` record (memory/lifecycle.rs:446 reads `anchor_hash` +
 * `->derived_from->source_file`). Path/hash provenance alone cannot anchor, so
 * the stage ingests first, then creates memories against the real record id.
 */
async function stageStructural(client, ids = {}) {
  const target = path.join(REPO, "src", "calculator.py");
  const control = path.join(REPO, "src", "report.py");
  const original = readFileSync(target, "utf8");
  const controlSource = [
    '"""Reporting helpers; control file that is deleted later."""',
    "",
    "",
    "def summarise(rows):",
    "    return len(rows)",
    "",
  ].join("\n");
  writeFileSync(control, controlSource);
  const hash = createHash("sha256").update(original).digest("hex");

  // 1. Index the tree so `source_file:[repo:ibis_test, 'src/calculator.py']`
  //    exists with an anchor_hash.
  const ingest0 = cli(["ingest", "code", "--path", REPO]);
  record("prep: ingest code creates source_file records", ingest0.code === 0, `exit=${ingest0.code}`, {
    stdout: ingest0.stdout.slice(-300),
    stderr: ingest0.stderr.slice(-300),
  });
  // The CLI call is a separate MCP session; reopen ours before the next call.
  await client.reinitialize();

  const sourceId = `source_file:[repo:ibis_test, 'src/calculator.py']`;
  const controlId = `source_file:[repo:ibis_test, 'src/report.py']`;

  const findMine = async (title, query) => {
    const res = await client.call("memory_search", {
      query,
      project_name: PROJECT,
      limit: 10,
      status: "all",
      review: "all",
    });
    return listOf(res.json).find((h) => h.title === title);
  };

  const derived = await client.call("memory_add", {
    project_name: PROJECT,
    kind: "gotcha",
    title: "Calculator divide rejects zero",
    content: "`divide` raises ValueError when the denominator is zero; callers must guard.",
    confidence: 0.9,
    visibility: "team",
    source_refs: sourceId,
    source_path: "src/calculator.py",
    source_hash: hash,
    details: JSON.stringify({ evidence: "structural anchor probe" }),
  });
  const id = derived.json && derived.json.id;
  record("derived memory links source_file via source_refs", !derived.isError && Boolean(id), id || "", {
    raw: derived.text.slice(0, 400),
  });

  // Controls: a pinned memory and a slow memory on the deleted control file.
  const pinnedAdded = await client.call("memory_add", {
    project_name: PROJECT,
    kind: "decision",
    title: "Pinned anchor control",
    content: "Control: pinned claim anchored to a file that is deleted later; it must stay current.",
    confidence: 0.9,
    visibility: "team",
    source_refs: controlId,
    details: JSON.stringify({ scope: "structural control", tradeoffs: "none" }),
  });
  const slowAdded = await client.call("memory_add", {
    project_name: PROJECT,
    kind: "gotcha",
    title: "Slow anchor control",
    content: "Control: slow-tier claim anchored to a file that is deleted later; it must stay current.",
    confidence: 0.9,
    visibility: "team",
    source_refs: controlId,
    tier: "slow",
    pin: false,
  });
  record(
    "pinned + slow control memories on the deleted file",
    !pinnedAdded.isError && !slowAdded.isError,
    `${pinnedAdded.json && pinnedAdded.json.id} / ${slowAdded.json && slowAdded.json.id}`,
    { pinned: pinnedAdded.text.slice(0, 200), slow: slowAdded.text.slice(0, 200) },
  );

  const base = await findMine("Calculator divide rejects zero", "Calculator divide rejects zero denominator guard");
  const baseState = base && base.dynamics ? base.dynamics.structural_state : undefined;
  record(
    "new derived memory starts with no invalidation state",
    Boolean(base) && (baseState === undefined || baseState === "" || baseState === "valid" || baseState === "intact"),
    `structural_state=${String(baseState)}`,
    { row: base },
  );

  // 2. Change the body (signature unchanged), delete the control, re-ingest.
  writeFileSync(target, original.replace("return a + b", "return a + b  # touched body"));
  rmSync(control);
  const ingest = cli(["ingest", "code", "--path", REPO]);
  record("ingest code after a body change + control deletion", ingest.code === 0, `exit=${ingest.code}`, {
    stdout: ingest.stdout.slice(-300),
    stderr: ingest.stderr.slice(-300),
  });
  await client.reinitialize();

  await new Promise((r) => setTimeout(r, 3000));
  const changed = await findMine("Calculator divide rejects zero", "Calculator divide rejects zero denominator guard");
  const changedState = changed && changed.dynamics ? changed.dynamics.structural_state : undefined;
  record(
    "body change marks structural_state=changed",
    Boolean(changed) && String(changedState) === "changed",
    `structural_state=${String(changedState)}`,
    { row: changed },
  );
  // Contract (memory/lifecycle.rs:407-413): a changed body/signature is a
  // penalty, not amnesia; the row stays `current`.
  record(
    "changed memory keeps status=current (penalty, not amnesia)",
    Boolean(changed) && changed.status === "current",
    `status=${String(changed && changed.status)}`,
  );

  const pinnedHit = await findMine("Pinned anchor control", "Pinned anchor control deleted file stays current");
  const pinnedState = pinnedHit && pinnedHit.dynamics ? pinnedHit.dynamics.structural_state : undefined;
  record(
    "pinned memory on a deleted file stays current",
    Boolean(pinnedHit) && pinnedHit.status === "current",
    `status=${String(pinnedHit && pinnedHit.status)} structural_state=${String(pinnedState)}`,
    { row: pinnedHit },
  );

  const slowHit = await findMine("Slow anchor control", "Slow anchor control deleted file stays current");
  record(
    "slow memory on a deleted file stays current",
    Boolean(slowHit) && slowHit.status === "current",
    `status=${String(slowHit && slowHit.status)} structural_state=${String(slowHit && slowHit.dynamics && slowHit.dynamics.structural_state)}`,
    { row: slowHit },
  );

  // 3. Baseline the delta, then delete the target and re-ingest.
  const before = { changed: await findMine("Calculator divide rejects zero", "Calculator divide rejects zero denominator guard") };
  rmSync(target);
  const ingest2 = cli(["ingest", "code", "--path", REPO]);
  record("ingest code after the target deletion", ingest2.code === 0, `exit=${ingest2.code}`);
  await client.reinitialize();
  await new Promise((r) => setTimeout(r, 3000));
  const gone = await findMine("Calculator divide rejects zero", "Calculator divide rejects zero denominator guard");
  const goneState = gone && gone.dynamics ? gone.dynamics.structural_state : undefined;
  const goneStatus = gone ? gone.status : undefined;
  record(
    "deletion marks structural_state=deleted and status=stale",
    Boolean(gone) && String(goneState) === "deleted" && goneStatus === "stale",
    `structural_state=${String(goneState)} status=${String(goneStatus)} (before=${before.changed && before.changed.status})`,
    { row: gone },
  );

  writeFileSync(target, original);
  return { id };
}

// ---------------------------------------------------------------------------
// Stage: decay — seed tiers/pins and observe the server-owned sweep
// ---------------------------------------------------------------------------
async function stageDecay(client) {
  const ids = [];
  for (let i = 0; i < 12; i += 1) {
    const res = await client.call("memory_add", {
      project_name: `${PROJECT}-decay`,
      kind: i % 3 === 0 ? "fact" : "gotcha",
      title: `Decay probe ${i}`,
      content: `Synthetic decay probe number ${i} used to exercise the batch decay sweep.`,
      confidence: 0.6,
      visibility: "team",
      tier: i % 4 === 0 ? "slow" : "fast",
      pin: i === 5,
    });
    ids.push({ i, id: res.json && res.json.id, tier: i % 4 === 0 ? "slow" : "fast", pin: i === 5 });
  }
  record("decay seed 12 memories (slow/fast, one pinned)", ids.every((x) => x.id), `${ids.filter((x) => x.id).length}/12`);

  const listed = await client.call("memory_list", {
    project_name: `${PROJECT}-decay`,
    limit: 50,
  });
  const rows = listOf(listed.json);
  const slowListed = await client.call("memory_list", {
    project_name: `${PROJECT}-decay`,
    limit: 50,
    tier: "slow",
  });
  const slowRows = listOf(slowListed.json);
  // memory_list is metadata-only; tiers/pins come from the dynamics block of
  // memory_search.
  const searched = await client.call("memory_search", {
    query: "Synthetic decay probe number tier slow fast pinned sweep",
    project_name: `${PROJECT}-decay`,
    limit: 50,
    tier: "slow,fast",
  });
  const hits = listOf(searched.json);
  const slow = hits.filter((h) => h.memory_tier === "slow").length;
  const fast = hits.filter((h) => h.memory_tier === "fast").length;
  const pins = hits.filter((h) => (h.dynamics && h.dynamics.pinned === true) || h.pinned === true).length;
  record(
    "tier is stored and filterable; the pinned probe is pinned in dynamics",
    rows.length === 12 && slowRows.length === 3 && slow > 0 && fast > 0 && pins >= 1,
    `listed=${rows.length} slowFilter=${slowRows.length} searchSlow=${slow} searchFast=${fast} pinned=${pins}`,
    { sample: hits.find((h) => h.dynamics && h.dynamics.pinned === true) },
  );
  writeFileSync(path.join(TEST_ROOT, "evidence", "decay-ids.json"), JSON.stringify(ids, null, 2));
  return { ids, slow, fast, pins };
}

// ---------------------------------------------------------------------------
// Runner
// ---------------------------------------------------------------------------
const STAGES = ["add", "read", "session", "review", "export", "structural", "decay"];

async function main() {
  const argv = process.argv.slice(2);
  const at = argv.indexOf("--stage");
  let stages = at >= 0 ? [argv[at + 1]] : ["all"];
  if (stages[0] === "all") stages = STAGES;

  if (!existsSync(BIN)) throw new Error(`missing test binary: ${BIN}`);
  const client = new McpClient(URL_MCP);  const init = await client.initialize();
  record("mcp initialize", Boolean(init), init && init.serverInfo ? init.serverInfo.name : "");

  const tools = await client.listTools();
  // 48 = the 63-tool registry minus the 15 config-gated ticketing tools on an
  // unconfigured store (`mcp_server::tool_visible`, F0.6).
  const names = tools.map((t) => t.name);
  const core = "memory_add,memory_search,memory_expand,load_session_context,capture_session_delta,memory_export,memory_import";
  const hasCore = core.split(",").every((n) => names.includes(n));
  record(
    "tools/list announces the core memory surface",
    tools.length === 48 && hasCore,
    `${tools.length} tool(s) (48 = 63 registry - 15 ticketing)`,
    { names },
  );

  let ids = loadIds();
  for (const stage of stages) {
    try {
      if (stage === "add") ids = await stageAdd(client);
      if (stage === "read") await stageRead(client, ids);
      if (stage === "session") await stageSession();
      if (stage === "review") await stageReview(client);
      if (stage === "export") await stageExport(client);
      if (stage === "structural") await stageStructural(client, loadIds());
      if (stage === "decay") await stageDecay(client);
    } catch (err) {
      record(`stage ${stage} aborted`, false, err && err.message ? err.message : String(err));
    }
  }
  console.log(`\nEvidence: ${EVIDENCE}`);
}

main().then(
  () => process.exit(0),
  (err) => {
    console.error(err && err.stack ? err.stack : String(err));
    process.exit(1);
  },
);
