"use strict";

/**
 * Headless render test for `media/activity.js`.
 *
 * The webview bundle is plain browser JS: this test runs it against a tiny DOM
 * stub and asserts that the three layouts (sidebar, operations, runtime) render
 * from realistic state without throwing, that hidden/dismissed rows disappear,
 * and that a row action is posted back to the extension host.
 */

const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

class DomNode {
  constructor(tag) {
    this.tagName = tag;
    this.children = [];
    this.parentNode = null;
    this.dataset = {};
    this.style = {};
    this.attributes = {};
    this.listeners = {};
    this.value = "";
    this.checked = false;
    this.options = [];
    this.disabled = false;
    this.tabIndex = 0;
    this._text = "";
    this.classList = { add: () => {}, remove: () => {}, contains: () => false };
  }

  set textContent(value) {
    this._text = String(value);
    this.children = [];
  }

  get textContent() {
    return this._text + this.children.map((child) => child.textContent).join("");
  }

  appendChild(child) {
    if (child.parentNode) child.parentNode.removeChild(child);
    child.parentNode = this;
    this.children.push(child);
    if (this.tagName === "select" && child.tagName === "option") {
      this.options.push(child);
    }
    return child;
  }

  removeChild(child) {
    this.children = this.children.filter((node) => node !== child);
    child.parentNode = null;
    if (this.tagName === "select") {
      this.options = this.options.filter((node) => node !== child);
    }
    return child;
  }

  remove() {
    if (this.parentNode) this.parentNode.removeChild(this);
  }

  setAttribute(name, value) {
    this.attributes[name] = String(value);
  }

  getAttribute(name) {
    return this.attributes[name];
  }

  addEventListener(type, listener) {
    if (!this.listeners[type]) this.listeners[type] = [];
    this.listeners[type].push(listener);
  }

  focus() {}

  scrollIntoView() {}

  setSelectionRange() {}

  closest(selector) {
    if (
      selector === "button[data-action]" &&
      this.tagName === "button" &&
      this.dataset.action
    ) {
      return this;
    }
    return null;
  }

  querySelector(selector) {
    const match = (node) => {
      if (selector.startsWith("[data-focus=")) {
        const key = selector.replace(/^\[data-focus="?/, "").replace(/"?\]$/, "");
        return node.dataset.focus === key;
      }
      return selector === "select" && node.tagName === "select";
    };
    const walk = (node) => {
      for (const child of node.children) {
        if (match(child)) return child;
        const found = walk(child);
        if (found) return found;
      }
      return null;
    };
    return walk(this);
  }

  querySelectorAll() {
    return [];
  }
}

const ids = {
  app: new DomNode("div"),
  capture: new DomNode("div"),
  search: new DomNode("div"),
};
const documentListeners = {};
const windowListeners = {};
const posted = [];

global.document = {
  activeElement: null,
  createElement: (tag) => new DomNode(tag),
  createTextNode: (text) => {
    const node = new DomNode("#text");
    node._text = String(text);
    return node;
  },
  getElementById: (id) => ids[id] || null,
  addEventListener: (type, listener) => {
    if (!documentListeners[type]) documentListeners[type] = [];
    documentListeners[type].push(listener);
  },
};
global.window = {
  addEventListener: (type, listener) => {
    if (!windowListeners[type]) windowListeners[type] = [];
    windowListeners[type].push(listener);
  },
};
global.acquireVsCodeApi = () => ({
  postMessage: (message) => posted.push(message),
  getState: () => undefined,
  setState: () => {},
});

vm.runInThisContext(
  fs.readFileSync(path.join(__dirname, "media", "activity.js"), "utf8"),
  { filename: "activity.js" },
);

function pushState(state) {
  for (const listener of windowListeners.message || []) {
    listener({ data: { type: "state", state } });
  }
}

function renderedText() {
  return ids.app.textContent;
}

function findButton(action) {
  const walk = (node) => {
    for (const child of node.children) {
      if (child.tagName === "button" && child.dataset.action === action) return child;
      const found = walk(child);
      if (found) return found;
    }
    return null;
  };
  return walk(ids.app);
}

const topology = {
  generated_at: new Date().toISOString(),
  server: {
    role: "standalone",
    version: "0.2.0",
    uptime_secs: 3720,
    mode: "standalone",
    port: 7777,
    duties: ["primary"],
    leases: 1,
    peers: 2,
  },
  clients: [
    {
      id: "sess_aaaaaaaaaaaa",
      name: "Visual Studio Code",
      version: "1.151",
      protocol: "streamable_http",
      transport: "streamable_http",
      actor: "agent:copilot",
      connected_at: new Date(Date.now() - 600000).toISOString(),
      last_seen: new Date(Date.now() - 5000).toISOString(),
      tool_calls: 12,
      errors: 0,
      last_tool: "memory_add",
      status: "connected",
    },
    {
      id: "sess_bbbbbbbbbbbb",
      name: "Cursor",
      version: "0.9",
      protocol: "stdio",
      transport: "stdio",
      actor: "agent:cursor",
      connected_at: new Date(Date.now() - 900000).toISOString(),
      last_seen: new Date(Date.now() - 120000).toISOString(),
      tool_calls: 3,
      errors: 2,
      last_tool: "analyze_logs",
      status: "stale",
    },
  ],
  database: {
    mode: "embedded",
    connected: true,
    sidecar: true,
    latency_ms: 0.8,
    size_bytes: 1024 * 1024,
    journal_bytes: 4096,
    tables: [{ table: "memory", rows: 42 }],
  },
  ai: {
    reasoning: { provider: "together", model: "deepseek", functional: true },
    embedding: { provider: "ollama", model: "nomic", functional: true },
    calls: 12,
    errors: 0,
    tokens: 1200,
    latency_p95_ms: 120.5,
    providers: [
      {
        id: "together/deepseek",
        calls: 12,
        errors: 0,
        tokens: 1200,
        latency_p95_ms: 120.5,
      },
    ],
    endpoints: [{ name: "together", kind: "openai_chat", host: "api.together.xyz" }],
  },
  health: { status: "ok", warnings: [], advice: [] },
};

const now = new Date().toISOString();
const events = [
  {
    seq: 1,
    id: "act_1",
    ts: now,
    kind: "tool",
    status: "running",
    tool: "analyze_logs",
    actor: "agent:copilot",
    client_id: "sess_aaaaaaaaaaaa",
    client_name: "Visual Studio Code",
    project: "ibis",
    title: "analyze_logs · ibis",
    message: "parsing 1.2k lines",
    progress: { done: 620, total: 1000, message: "parsing 1.2k lines" },
    refs: {},
  },
  {
    seq: 2,
    id: "act_2",
    ts: now,
    kind: "tool",
    status: "error",
    tool: "memory_add",
    actor: "agent:cursor",
    client_name: "Cursor",
    project: "ibis",
    title: "memory_add · ibis",
    error: "database not connected",
    refs: {},
  },
  {
    seq: 3,
    id: "act_3",
    ts: now,
    kind: "memory",
    status: "ok",
    tool: "memory_add",
    project: "ibis",
    title: "decision · Vendor ide-host",
    refs: { memory_id: "memory:mem_1" },
  },
];

const baseState = {
  mode: "sse",
  connected: true,
  lastError: "",
  events,
  summary: { running: 1, queued: 0, failed: 1, total: 3 },
  pending: [
    { id: "mem_2", title: "Pending row", kind: "decision", updated_at: now },
  ],
  logSources: [],
  health: { status: "ok", warnings: [] },
  workspaceName: "ibis-assistant",
  actor: "fabio",
  defaultKind: "fact",
  topology,
  workspace: {
    repos: [
      { name: "ibis-assistant", in_ibis: true, memories: 3, files: 10 },
      { name: "other", in_ibis: false, memories: 0 },
    ],
    error: "",
    loading: false,
    needed: true,
    configured: false,
  },
  usage: [
    { title: "Session contract", description: "Load context once." },
    { title: "Tool map", description: "why_changed · memory_search." },
  ],
  operations: {
    dismissed: [],
    hiddenStale: false,
    filter: { actor: "", client: "" },
  },
};

test("sidebar renders the at-a-glance sections and no capture form", () => {
  pushState({ ...baseState, view: "sidebar" });
  const text = renderedText();
  for (const needle of [
    "Needs attention",
    "In progress",
    "New discoveries",
    "Workspace",
  ]) {
    assert.ok(text.includes(needle), `sidebar missing ${needle}`);
  }
  assert.ok(!text.includes("Quick capture"), "sidebar must not render Quick capture");
});

test("operations renders the filter table and the memory search", () => {
  pushState({ ...baseState, view: "operations" });
  const text = renderedText();
  for (const needle of ["Operation", "Client", "Project", "New memory", "Find memory"]) {
    assert.ok(text.includes(needle), `operations missing ${needle}`);
  }
});

test("runtime renders the grouped MCP clients and the usage contract", () => {
  pushState({ ...baseState, view: "runtime" });
  const text = renderedText();
  for (const needle of [
    "MCP clients",
    "Visual Studio Code",
    "Cursor",
    "Usage",
    "Session contract",
  ]) {
    assert.ok(text.includes(needle), `runtime missing ${needle}`);
  }
});

test("a row action is posted back to the extension host", () => {
  pushState({ ...baseState, view: "sidebar" });
  const button = findButton("openOperations");
  assert.ok(button, "openOperations button not found");
  for (const listener of documentListeners.click || []) {
    listener({ target: button });
  }
  assert.ok(
    posted.some((message) => message.action === "openOperations"),
    "openOperations action not posted",
  );
});

test("hide stale drops the stale client", () => {
  pushState({
    ...baseState,
    view: "runtime",
    operations: {
      dismissed: [],
      hiddenStale: true,
      filter: { actor: "", client: "" },
    },
  });
  assert.ok(!renderedText().includes("Cursor"), "stale client still rendered");
});

test("dismissed rows disappear from operations", () => {
  pushState({
    ...baseState,
    view: "operations",
    operations: {
      dismissed: [{ id: "act_2", at: Date.now() }],
      hiddenStale: false,
      filter: { actor: "", client: "" },
    },
  });
  assert.ok(!renderedText().includes("memory_add"), "dismissed row still rendered");
});

test("empty surfaces render honest placeholders", () => {
  pushState({ ...baseState, view: "runtime", topology: null });
  assert.ok(renderedText().includes("Topology is unavailable"));
  pushState({ ...baseState, view: "operations", events: [], pending: [] });
  assert.ok(renderedText().includes("No operations match"));
});

test("runtime groups 30 clients across 10 actors without dropping any", () => {
  const clients = [];
  for (let actor = 0; actor < 10; actor += 1) {
    for (let session = 0; session < 3; session += 1) {
      clients.push({
        id: `sess_${actor}_${session}`,
        name: `Client ${actor}`,
        version: "1.0",
        protocol: "streamable_http",
        transport: "streamable_http",
        actor: `agent:agent-${actor}`,
        connected_at: new Date().toISOString(),
        last_seen: new Date(Date.now() - session * 1000).toISOString(),
        tool_calls: session + 1,
        errors: session === 2 ? 1 : 0,
        last_tool: "memory_list",
        status: session === 2 ? "stale" : "connected",
      });
    }
  }
  pushState({
    ...baseState,
    view: "runtime",
    topology: { ...topology, clients },
  });
  const text = renderedText();
  assert.ok(text.includes("Agent-9"), "last actor group missing");
  assert.ok(text.includes("30"), "client count missing");
});
