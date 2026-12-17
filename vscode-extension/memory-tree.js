"use strict";

/**
 * "Ibis Assistant" Memory view (WQ-15): a live overview of typed memory via
 * MCP `memory_list` (metadata browse, no embedding), free-text semantic search
 * via `memory_search`, and a read-only detail editor filled from MCP
 * `memory_expand` (fallback: the search summary).
 *
 * Kind browse and search honor `ibis.memory.statusFilter` (F4 §A.2):
 * `current` (default) passes `status: current` to the tools, `all` passes
 * the explicit `all` marker so superseded/archived/stale rows surface — the
 * view title carries an `all` description while the unfiltered browse is
 * active, and the title-bar filter button toggles the setting.
 *
 * Roots: `pending review` (only when non-empty), `recent` (latest current
 * memories across kinds), only non-empty kind roots, and `workstreams` (folded
 * into this view, only when non-empty). An empty store renders the
 * `viewsWelcome` state instead of zero buckets. `memory_workstream_list` feeds
 * the workstream root; `memory_list({workstream})` feeds its children under the
 * same status filter.
 *
 * Entry nodes carry the inline curation menu (F4 §A.4): Share / Archive /
 * Supersede / Update content / Correct through the mutating MCP tools, with
 * the owner-based Update guard and runtime governance surfaced as toasts.
 *
 * Focus refresh re-derives the embedding-free overview; search results are
 * cached and never re-run automatically (rerunning Search re-executes).
 */

const vscode = require("vscode");

const MEMORY_KINDS = [
  { kind: "decision", icon: "law" },
  { kind: "fix", icon: "wrench" },
  { kind: "rule", icon: "checklist" },
  { kind: "constraint", icon: "lock" },
  { kind: "gotcha", icon: "warning" },
  { kind: "design", icon: "lightbulb" },
  { kind: "fact", icon: "info" },
  { kind: "ask", icon: "question" },
];

const SEARCH_LIMIT = 50;
const KIND_LIMIT = 100;
const RECENT_LIMIT = 20;

/**
 * The memory-tree status filter (F4 §A.2): `current` (default) or `all`.
 * Anything unexpected degrades to `current`.
 * @param {vscode.WorkspaceConfiguration} cfg
 * @returns {"current" | "all"}
 */
function statusFilterOf(cfg) {
  return cfg.get("memory.statusFilter", "current") === "all" ? "all" : "current";
}

/**
 * Writes the status filter to the most specific scope that already set it
 * (user settings otherwise), so a workspace override can never shadow the
 * view-title toggle.
 * @param {vscode.WorkspaceConfiguration} cfg
 * @param {"current" | "all"} value
 */
async function updateStatusFilter(cfg, value) {
  const inspected = cfg.inspect("memory.statusFilter");
  let target = vscode.ConfigurationTarget.Global;
  if (inspected && inspected.workspaceFolderValue !== undefined) {
    target = vscode.ConfigurationTarget.WorkspaceFolder;
  } else if (inspected && inspected.workspaceValue !== undefined) {
    target = vscode.ConfigurationTarget.Workspace;
  }
  await cfg.update("memory.statusFilter", value, target);
}

/**
 * Actor identity for the Update-content guard (F4 §A.4) and the attach-mode
 * `X-Ibis-Actor` header (F4 §B.4, live since A5): the explicit
 * `ibis.identity.actor` setting or the `IBIS_ACTOR` environment variable.
 * Rows owned by the anonymous local actor (`"unknown"`) stay editable; named
 * rows are editable only by their owner.
 * @param {vscode.WorkspaceConfiguration} cfg
 * @returns {string}
 */
function configuredActor(cfg) {
  const setting = String(cfg.get("identity.actor", "")).trim();
  return setting || String(process.env.IBIS_ACTOR || "").trim();
}

/**
 * The Update-content guard (F4 §A.4): the menu item is offered only on rows
 * the caller owns. Anonymous local team rows (`owner: "unknown"`) and rows
 * matching the configured actor qualify; empty owners are git-claim rows
 * (files carry no owner — the row is the owner registry) and never qualify.
 * @param {Record<string, any>} memory
 * @param {vscode.WorkspaceConfiguration} cfg
 * @returns {boolean}
 */
function ownedByMe(memory, cfg) {
  const owner = String(memory.owner || "").trim();
  if (owner === "unknown") {
    return true;
  }
  if (!owner) {
    return false;
  }
  const actor = configuredActor(cfg);
  return Boolean(actor) && owner === actor;
}

/**
 * WQ-12 T1.3: a memory waiting for the human review queue
 * (`details.review="pending"`). Pending rows are hidden from the default
 * read paths; the tree surfaces them with a badge and the review actions.
 * @param {Record<string, any>} memory
 * @returns {boolean}
 */
function pendingReview(memory) {
  const details = memory && memory.details;
  return Boolean(
    details && String(details.review || "").trim().toLowerCase() === "pending",
  );
}

/**
 * @param {string} query
 * @returns {string}
 */
function searchKey(query) {
  return `search:${query}`;
}

/**
 * Renders the parent-count badge: a plain number, `N+` when the fetch hit
 * the limit cap (more entries exist than loaded).
 * @param {{ n: number, capped: boolean }} count
 * @returns {string}
 */
function countLabel({ n, capped }) {
  return capped ? `${n}+` : String(n);
}

/**
 * @param {string} text
 * @returns {Array<Record<string, unknown>>}
 */
function parseMemoryArray(text) {
  let parsed;
  try {
    parsed = JSON.parse(text);
  } catch {
    throw new Error(`unexpected memory list output: ${String(text).slice(0, 120)}`);
  }
  if (parsed && Array.isArray(parsed.results)) {
    parsed = parsed.results;
  }
  if (!Array.isArray(parsed)) {
    throw new Error("unexpected memory list payload (expected an array)");
  }
  return parsed;
}

/** Parses a mutation tool result (`{id, status}` JSON or raw text). */
function parseToolResult(text) {
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

/**
 * @param {Record<string, any>} memory
 * @returns {vscode.MarkdownString}
 */
function memoryTooltip(memory) {
  const tooltip = new vscode.MarkdownString();
  tooltip.isTrusted = false;
  tooltip.appendMarkdown(
    [
      `**${memory.title || memory.id}**`,
      "",
      String(memory.content || "").slice(0, 400),
      "",
      `_${memory.kind || "memory"}${memory.status ? ` · ${memory.status}` : ""}${
        memory.visibility ? ` · ${memory.visibility}` : ""
      }_`,
    ].join("\n"),
  );
  return tooltip;
}

/**
 * @param {string} label
 * @param {{ collapsible?: vscode.TreeItemCollapsibleState, icon?: string, contextValue?: string,
 *           command?: vscode.Command, description?: string, tooltip?: vscode.MarkdownString }} [opts]
 */
function treeItem(label, opts = {}) {
  const item = new vscode.TreeItem(label, opts.collapsible ?? vscode.TreeItemCollapsibleState.None);
  if (opts.icon) {
    item.iconPath = new vscode.ThemeIcon(opts.icon);
  }
  if (opts.contextValue) {
    item.contextValue = opts.contextValue;
  }
  if (opts.command) {
    item.command = opts.command;
  }
  if (opts.description !== undefined) {
    item.description = opts.description;
  }
  if (opts.tooltip !== undefined) {
    item.tooltip = opts.tooltip;
  }
  return item;
}

/**
 * Shared tree-node wrapper: keeps plain data on the item so refresh logic can
 * re-derive everything from settings without caching stale entries.
 */
class MemoryNode {
  constructor(label, opts, data) {
    this.item = treeItem(label, opts);
    this.data = data || {};
  }
}

/**
 * Typed entry row shared by both views (kind browse, search, workstream
 * children). The curation payload rides on the TreeItem (`ibisMemory`) so
 * `view/item/context` menu commands receive it with the item; the
 * `contextValue` variant carries the Update-content guard (F4 §A.4): only
 * owner-matching rows become `ibisMemoryEntryUpdatable`.
 * @param {Record<string, any>} memory
 * @param {string} [kindIcon]
 * @param {vscode.WorkspaceConfiguration} [cfg]
 */
function entryNode(memory, kindIcon, cfg) {
  const kindMeta = MEMORY_KINDS.find((k) => k.kind === memory.kind);
  const pending = pendingReview(memory);
  const description = [
    pending ? "pending" : "",
    memory.store === "git" ? "git" : "",
    memory.status && memory.status !== "current" ? memory.status : "",
    memory.visibility === "personal" ? "personal" : "",
    Array.isArray(memory.tags) && memory.tags.length ? memory.tags.slice(0, 3).join(", ") : "",
  ]
    .filter(Boolean)
    .join(" · ");
  const tooltip = memoryTooltip(memory);
  if (pending) {
    tooltip.appendMarkdown(
      "\n\n_Pending review — accept or archive from the context menu._",
    );
  }
  if (memory.store === "git") {
    // F4 §A.4: git-owned claims keep every curation action disabled — the
    // file in .ibis/claims/ is the source of truth and the runtime rejects
    // the mutating calls anyway.
    tooltip.appendMarkdown(
      "\n\n_Repo is source of truth — supersede via `.ibis/claims/` commit._",
    );
  }
  const node = new MemoryNode(
    memory.title || memory.id,
    {
      icon: kindMeta ? kindMeta.icon : kindIcon || "bookmark",
      contextValue: memory.store === "git"
        ? "ibisMemoryEntryGit"
        : pending
          ? "ibisMemoryEntryPending"
          : cfg && ownedByMe(memory, cfg)
            ? "ibisMemoryEntryUpdatable"
            : "ibisMemoryEntry",
      description,
      tooltip,
      command: {
        command: "ibis.memory.openDetail",
        title: "Open memory detail",
        arguments: [memory],
      },
    },
    { type: "entry", memory },
  );
  node.item.ibisMemory = memory;
  return node;
}

class MemoryTreeDataProvider {
  /**
   * @param {{ getConfig: () => vscode.WorkspaceConfiguration,
   *           resolveBackend: (host: any, cfg: vscode.WorkspaceConfiguration) => Promise<any>,
   *           logLine: (message: string) => void }} api
   * @param {Record<string, any>} host ide-host exports (callMcpTool, ...)
   */
  constructor(api, host) {
    this.api = api;
    this.host = host;
    this.searchQuery = "";
    /** Loaded-entry count per tree parent (kind or search): { n, capped }. */
    this.counts = new Map();
    /** Entries cached from the overview fetch: expanding a kind is free. */
    this.entriesByKind = new Map();
    /** Latest current memories across every kind (the "recent" root). */
    this.recentEntries = [];
    /** Pending review rows (the "pending review" root). */
    this.pendingEntries = [];
    /** Pending-review count for the dedicated queue root. */
    this.pendingCount = 0;
    /** Workstream roots (folded into this view). */
    this.workstreams = [];
    /** Cached search results: focus refreshes never re-run the embedding. */
    this.searchEntries = null;
    this.searchError = "";
    /** Last overview failure (all reads failed): rendered as an error root. */
    this.lastError = "";
    /** Identity-stable roots: element-scoped fires hit the exact instances. */
    this.pendingNodeRef = null;
    this.recentNodeRef = null;
    this.workstreamsNodeRef = null;
    /** Identity-stable kind roots. */
    this.kindNodes = new Map();
    this._onDidChangeTreeData = new vscode.EventEmitter();
    this.onDidChangeTreeData = this._onDidChangeTreeData.event;
  }

  refresh() {
    this._onDidChangeTreeData.fire();
  }
  /**
   * @param {string} query
   */
  async search(query) {
    this.searchQuery = query;
    this.searchEntries = null;
    this.searchError = "";
    try {
      this.searchEntries = await this.fetchEntries(query, "");
    } catch (err) {
      this.searchError = err && err.message ? err.message : String(err);
      this.api.logLine(`memory tree: search failed: ${this.searchError}`);
    }
    this.refresh();
  }

  /**
   * Builds (once) and re-renders a kind root; stable identity keeps the
   * element-scoped fires convergent across refresh cycles.
   * @param {{ kind: string, icon: string }} kindMeta
   * @returns {MemoryNode}
   */
  kindNode({ kind, icon }) {
    let node = this.kindNodes.get(kind);
    if (!node) {
      node = new MemoryNode(
        kind,
        {
          collapsible: vscode.TreeItemCollapsibleState.Collapsed,
          icon,
          contextValue: "ibisMemoryKind",
        },
        { type: "kind", kind, icon },
      );
      this.kindNodes.set(kind, node);
    }
    const count = this.counts.get(kind);
    node.item.description = count ? countLabel(count) : undefined;
    return node;
  }

  /**
   * WQ-12 T1.5 closure: the review queue is a first-class root, not only a
   * hidden filter. `memory_review(action=list)` feeds it; the entry rows keep
   * the `pending` badge and the Accept/Archive actions from T1.3.
   * @returns {MemoryNode}
   */
  pendingNode() {
    if (!this.pendingNodeRef) {
      this.pendingNodeRef = new MemoryNode(
        "pending review",
        {
          collapsible: vscode.TreeItemCollapsibleState.Collapsed,
          icon: "eye",
          contextValue: "ibisMemoryPendingRoot",
        },
        { type: "pending" },
      );
    }
    this.pendingNodeRef.item.description = String(this.pendingCount);
    return this.pendingNodeRef;
  }

  /**
   * WQ-15: the agent-sidecar root — the latest current memories across every
   * kind, ordered by `updated_at` (the backend's `memory_list` order).
   * @returns {MemoryNode}
   */
  recentNode() {
    if (!this.recentNodeRef) {
      this.recentNodeRef = new MemoryNode(
        "recent",
        {
          collapsible: vscode.TreeItemCollapsibleState.Expanded,
          icon: "history",
          contextValue: "ibisMemoryRecent",
        },
        { type: "recent" },
      );
    }
    this.recentNodeRef.item.description = String(this.recentEntries.length);
    return this.recentNodeRef;
  }

  /**
   * WQ-15: workstreams folded into the Memory view (no empty second panel).
   * @returns {MemoryNode}
   */
  workstreamsNode() {
    if (!this.workstreamsNodeRef) {
      this.workstreamsNodeRef = new MemoryNode(
        "workstreams",
        {
          collapsible: vscode.TreeItemCollapsibleState.Collapsed,
          icon: "project",
          contextValue: "ibisWorkstreamsRoot",
        },
        { type: "workstreams" },
      );
    }
    this.workstreamsNodeRef.item.description = String(this.workstreams.length);
    return this.workstreamsNodeRef;
  }

  /**
   * @param {string} message
   * @returns {MemoryNode}
   */
  errorNode(message) {
    const short = String(message)
      .replace(/^unexpected memory list output:\s*/, "")
      .replace(/\s+/g, " ")
      .slice(0, 140);
    const node = new MemoryNode(`error: ${short}`, {
      icon: "error",
      description: "click for status",
      command: { command: "ibis.status", title: "Ibis Assistant: Status" },
    });
    return node;
  }

  /**
   * @param {MemoryNode | undefined} element
   * @returns {Promise<MemoryNode[]>}
   */
  async getChildren(element) {
    if (!element) {
      const roots = [];
      if (this.pendingCount > 0) roots.push(this.pendingNode());
      if (this.recentEntries.length > 0) roots.push(this.recentNode());
      for (const meta of MEMORY_KINDS) {
        const count = this.counts.get(meta.kind);
        if (count && count.n > 0) roots.push(this.kindNode(meta));
      }
      if (this.workstreams.length > 0) roots.push(this.workstreamsNode());
      if (this.searchQuery) {
        const count = this.searchEntries ? this.searchEntries.length : null;
        roots.push(
          new MemoryNode(
            `search: "${this.searchQuery}"`,
            {
              collapsible: vscode.TreeItemCollapsibleState.Collapsed,
              icon: "search",
              contextValue: "ibisMemorySearch",
              description: count === null ? "search results" : String(count),
            },
            { type: "search", query: this.searchQuery },
          ),
        );
      }
      if (roots.length === 1 && this.lastError) {
        roots.push(this.errorNode(this.lastError));
      }
      return roots;
    }

    const { type, kind, icon, query, ws } = element.data;
    try {
      if (type === "pending") {
        if (this.pendingEntries.length === 0) {
          this.pendingEntries = await this.fetchPending();
        }
        return this.pendingEntries.map((memory) => entryNode(memory, "eye", this.api.getConfig()));
      }
      if (type === "recent") {
        return this.recentEntries.map((memory) =>
          entryNode(memory, undefined, this.api.getConfig()),
        );
      }
      if (type === "kind") {
        let entries = this.entriesByKind.get(kind);
        if (!entries) {
          entries = await this.fetchEntries("", kind);
          this.entriesByKind.set(kind, entries);
          this.counts.set(kind, {
            n: entries.length,
            capped: entries.length >= KIND_LIMIT,
          });
        }
        return entries.map((memory) => entryNode(memory, icon, this.api.getConfig()));
      }
      if (type === "search") {
        if (this.searchError) return [this.errorNode(this.searchError)];
        const entries = this.searchEntries || [];
        return entries.map((memory) => entryNode(memory, "search", this.api.getConfig()));
      }
      if (type === "workstreams") {
        return this.workstreams.map((row) => {
          const node = new MemoryNode(
            row.name || row.id,
            {
              collapsible: vscode.TreeItemCollapsibleState.Collapsed,
              icon: "project",
              contextValue: "ibisWorkstream",
              description: `${row.current_count} current`,
              tooltip: workstreamTooltip(row),
            },
            { type: "workstream", ws: row },
          );
          node.item.ibisWorkstream = row;
          return node;
        });
      }
      if (type === "workstream") {
        const entries = await this.fetchWorkstreamEntries(ws);
        return entries.map((memory) => entryNode(memory, undefined, this.api.getConfig()));
      }
    } catch (err) {
      const message = err && err.message ? err.message : String(err);
      this.api.logLine(`memory tree fetch failed: ${message}`);
      return [this.errorNode(message)];
    }
    return [];
  }

  /**
   * One overview pass: recent + pending + workstreams + per-kind counts. The
   * per-kind `memory_list` responses are cached, so expanding a kind costs no
   * extra call until the next refresh.
   */
  async refreshCounts() {
    const requests = [
      this.fetchRecent(),
      this.fetchPending(),
      this.fetchWorkstreams(),
      ...MEMORY_KINDS.map(({ kind }) => this.fetchEntries("", kind)),
    ];
    const results = await Promise.allSettled(requests);
    let failures = 0;
    const recent = results[0];
    if (recent.status === "fulfilled") this.recentEntries = recent.value;
    else failures += 1;
    const pending = results[1];
    if (pending.status === "fulfilled") {
      this.pendingEntries = pending.value;
      this.pendingCount = pending.value.length;
    } else failures += 1;
    const workstreams = results[2];
    if (workstreams.status === "fulfilled") this.workstreams = workstreams.value;
    else failures += 1;
    MEMORY_KINDS.forEach(({ kind }, index) => {
      const result = results[index + 3];
      if (result.status !== "fulfilled") {
        failures += 1;
        return;
      }
      this.entriesByKind.set(kind, result.value);
      this.counts.set(kind, {
        n: result.value.length,
        capped: result.value.length >= KIND_LIMIT,
      });
    });
    this.lastError =
      failures === results.length
        ? "memory backend unreachable"
        : "";
  }

  /**
   * Focus refresh: the overview is metadata-only (embedding-free), so every
   * non-search root re-derives from it. Search results are cached and never
   * re-run automatically.
   */
  async refreshOnFocus() {
    const t0 = Date.now();
    try {
      await this.refreshCounts();
    } catch {
      /* keep the last known counts */
    }
    this.refresh();
    this.api.logLine(`memory tree: focus refresh in ${Date.now() - t0}ms`);
  }

  /**
   * @returns {"current" | "all"}
   */
  statusFilter() {
    return statusFilterOf(this.api.getConfig());
  }

  /**
   * Kind browse uses `memory_list` (metadata, no embedding — instant);
   * free-text search keeps `memory_search` (semantic, one call). Both honor
   * the status filter: `current` passes the explicit status, `all` passes
   * the server-side `all` marker (F4 §A.2).
   * @param {string} query
   * @param {string} kind
   * @returns {Promise<Array<Record<string, any>>>}
   */
  async fetchEntries(query, kind) {
    const cfg = this.api.getConfig();
    const status = statusFilterOf(cfg);
    const t0 = Date.now();
    const backend = await this.api.resolveBackend(this.host, cfg);
    const text = kind
      ? await this.host.callMcpTool(backend, "memory_list", { kind, limit: KIND_LIMIT, status })
      : await this.host.callMcpTool(backend, "memory_search", { query, limit: SEARCH_LIMIT, status });
    const entries = parseMemoryArray(text);
    this.api.logLine(
      kind
        ? `memory tree: kind=${kind} status=${status} via memory_list in ${Date.now() - t0}ms, ${entries.length} entries`
        : `memory tree: search "${query}" status=${status} via memory_search in ${Date.now() - t0}ms, ${entries.length} entries`,
    );
    return entries;
  }

  /**
   * Latest current memories across every kind (the "recent" root). One
   * embedding-free `memory_list` call, ordered by `updated_at` server-side.
   * @returns {Promise<Array<Record<string, any>>>}
   */
  async fetchRecent() {
    const cfg = this.api.getConfig();
    const status = statusFilterOf(cfg);
    const t0 = Date.now();
    const backend = await this.api.resolveBackend(this.host, cfg);
    const text = await this.host.callMcpTool(backend, "memory_list", {
      limit: RECENT_LIMIT,
      status,
    });
    const entries = parseMemoryArray(text);
    this.api.logLine(
      `memory tree: recent status=${status} via memory_list in ${Date.now() - t0}ms, ${entries.length} entries`,
    );
    return entries;
  }

  /**
   * Children of one workstream (on demand; not part of the overview).
   * @param {Record<string, any>} ws
   * @returns {Promise<Array<Record<string, any>>>}
   */
  async fetchWorkstreamEntries(ws) {
    const cfg = this.api.getConfig();
    const status = statusFilterOf(cfg);
    const t0 = Date.now();
    const backend = await this.api.resolveBackend(this.host, cfg);
    const text = await this.host.callMcpTool(backend, "memory_list", {
      workstream: ws.id || ws.name,
      limit: KIND_LIMIT,
      status,
    });
    const entries = parseMemoryArray(text);
    this.api.logLine(
      `memory tree: workstream=${ws.name || ws.id} status=${status} via memory_list in ${
        Date.now() - t0
      }ms, ${entries.length} entries`,
    );
    return entries;
  }

  /**
   * Workstreams are folded into this view; one read-only call per refresh.
   * @returns {Promise<Array<Record<string, any>>>}
   */
  async fetchWorkstreams() {
    const t0 = Date.now();
    const backend = await this.api.resolveBackend(this.host, this.api.getConfig());
    const text = await this.host.callMcpTool(backend, "memory_workstream_list", {});
    const rows = parseMemoryArray(text);
    this.api.logLine(
      `memory tree: memory_workstream_list in ${Date.now() - t0}ms, ${rows.length} rows`,
    );
    return rows;
  }

  /**
   * WQ-12 T1.5 closure: the dedicated review queue root reads
   * `memory_review(action=list)` (not the kind browse), so pending rows are
   * visible without widening the status filter.
   * @returns {Promise<Array<Record<string, any>>>}
   */
  async fetchPending() {
    const cfg = this.api.getConfig();
    const t0 = Date.now();
    const backend = await this.api.resolveBackend(this.host, cfg);
    const text = await this.host.callMcpTool(backend, "memory_review", {
      action: "list",
      limit: KIND_LIMIT,
    });
    let entries;
    try {
      const parsed = JSON.parse(text);
      entries = Array.isArray(parsed && parsed.memories)
        ? parsed.memories
        : parseMemoryArray(text);
    } catch {
      entries = parseMemoryArray(text);
    }
    this.api.logLine(
      `memory tree: pending review via memory_review in ${Date.now() - t0}ms, ${entries.length} entries`,
    );
    return entries;
  }

  /**
   * @param {MemoryNode} element
   * @returns {vscode.TreeItem}
   */
  getTreeItem(element) {
    return element.item;
  }
}

/**
 * Refresh-on-focus subscription (F4 §A.4/A.5), guarded: portable VS Code
 * builds may lack `window.onDidChangeTreeViewVisibility` — a hard call aborts
 * activation mid-`registerMemoryTree`, before the memory detail provider
 * registers, and every detail open then fails "Unable to resolve resource"
 * (seen on build a717861c07, 05/11).
 * @param {vscode.ExtensionContext} context
 * @param {(event: { viewId: string, visible: boolean }) => void} handler
 */
function subscribeTreeViewVisibility(context, handler) {
  if (typeof vscode.window.onDidChangeTreeViewVisibility !== "function") {
    return;
  }
  context.subscriptions.push(vscode.window.onDidChangeTreeViewVisibility(handler));
}

/**
 * Read-only virtual document for memory details (scheme `ibis-memory`); the
 * payload rides in the Uri query so reopening the same entry re-renders.
 */
function registerMemoryDetailProvider(context) {
  context.subscriptions.push(
    vscode.workspace.registerTextDocumentContentProvider("ibis-memory", {
      provideTextDocumentContent(uri) {
        let detail = {};
        try {
          detail = JSON.parse(uri.query || "{}");
        } catch {
          return "# Ibis memory\n\n(unreadable detail payload)";
        }
        return renderMemoryMarkdown(detail);
      },
    }),
  );
}

/**
 * @param {Record<string, any>} detail
 * @returns {string}
 */
function renderMemoryMarkdown(detail) {
  const meta = [
    `**Kind:** ${detail.kind || "?"}`,
    `**Status:** ${detail.status || "current"}`,
    `**Visibility:** ${detail.visibility || "team"}`,
    detail.owner ? `**Owner:** ${detail.owner}` : "",
    Array.isArray(detail.tags) && detail.tags.length ? `**Tags:** ${detail.tags.join(", ")}` : "",
    detail.confidence ? `**Confidence:** ${detail.confidence}` : "",
    detail.updated_at ? `**Updated:** ${detail.updated_at}` : "",
    detail.store === "git" ? `**Store:** git claim (repo is source of truth)` : "",
  ].filter(Boolean);

  const chain = Array.isArray(detail.supersedes_chain) ? detail.supersedes_chain : [];
  const extra = [
    chain.length ? `\n_Supersedes chain: ${chain.length} earlier version(s)._` : "",
    Array.isArray(detail.derived_from) && detail.derived_from.length
      ? `\n_Derived from: ${detail.derived_from.join(", ")}._`
      : "",
  ].filter(Boolean);

  return [
    `# ${detail.title || detail.id || "Memory"}`,
    "",
    meta.join(" · "),
    ...extra,
    "",
    "---",
    "",
    String(detail.content || "(no content)"),
    "",
    "",
  ].join("\n");
}

/**
 * Open the detail editor for a memory entry (search summary, enriched with
 * `memory_expand` when the runtime can expand the id).
 * @param {{ getConfig: () => vscode.WorkspaceConfiguration,
 *           resolveBackend: (host: any, cfg: vscode.WorkspaceConfiguration) => Promise<any>,
 *           logLine: (message: string) => void }} api
 * @param {Record<string, any>} host
 * @param {Record<string, any>} entry
 */
async function openMemoryDetail(api, host, entry) {
  let detail = { ...entry };
  try {
    const backend = await api.resolveBackend(host, api.getConfig());
    const t0 = Date.now();
    const text = await host.callMcpTool(backend, "memory_expand", { id: entry.id });
    const expanded = JSON.parse(text);
    api.logLine(
      `memory detail: memory_expand ${entry.id} in ${Date.now() - t0}ms (chain=${
        Array.isArray(expanded && expanded.supersedes_chain) ? expanded.supersedes_chain.length : 0
      })`,
    );
    if (expanded && expanded.memory) {
      detail = { ...detail, ...expanded.memory };
    }
  } catch (err) {
    api.logLine(
      `memory_expand unavailable (${err && err.message ? err.message : err}); showing search summary`,
    );
  }
  const safeTitle = String(detail.title || detail.id || "memory")
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 60) || "memory";
  const uri = vscode.Uri.from({
    scheme: "ibis-memory",
    path: `/memory/${detail.kind || "memory"}/${safeTitle}.md`,
    query: JSON.stringify(detail),
  });
  await vscode.window.showTextDocument(uri, { preview: true });
}

/**
 * Wire the activity-bar view, its commands, and the detail provider.
 * @param {vscode.ExtensionContext} context
 * @param {{ getConfig: () => vscode.WorkspaceConfiguration,
 *           resolveBackend: (host: any, cfg: vscode.WorkspaceConfiguration) => Promise<any>,
 *           logLine: (message: string) => void }} api
 * @param {Record<string, any>} host
 */
function registerMemoryTree(context, api, host) {
  const provider = new MemoryTreeDataProvider(api, host);
  const treeView = vscode.window.createTreeView("ibis.memoryExplorer", {
    treeDataProvider: provider,
    showCollapseAll: true,
  });
  /**
   * Re-derives the whole tree from `ibis.memory.statusFilter` (F4 §A.2): the
   * view title carries an `all` description while the unfiltered browse is
   * active, and counts are refetched under the new filter (stale counts
   * from the other filter would mislabel the root badges).
   * @returns {Promise<"current" | "all">}
   */
  async function applyStatusFilter() {
    const filter = provider.statusFilter();
    provider.counts.clear();
    provider.entriesByKind.clear();
    provider.searchEntries = null;
    treeView.description = filter === "all" ? "all" : undefined;
    await provider.refreshCounts().catch(() => {});
    provider.refresh();
    api.logLine(`memory tree: status filter ${filter}`);
    return filter;
  }

  context.subscriptions.push(
    treeView,
    vscode.commands.registerCommand("ibis.memory.toggleStatusFilter", async () => {
      const next = provider.statusFilter() === "all" ? "current" : "all";
      await updateStatusFilter(api.getConfig(), next);
    }),
    vscode.workspace.onDidChangeConfiguration((event) => {
      if (event.affectsConfiguration("ibis.memory.statusFilter")) {
        applyStatusFilter().catch(() => {});
      }
    }),
    vscode.commands.registerCommand("ibis.memory.refresh", async () => {
      // Visible feedback (owner request 03/11): a spinner in the view title
      // while the re-fetch cycle runs — the fire() → getChildren work happens
      // inside VS Code's render, so the wait is a bounded grace period.
      await vscode.window.withProgress(
        { location: { viewId: "ibis.memoryExplorer" }, title: "Ibis: refreshing memory…" },
        async () => {
          const t0 = Date.now();
          api.logLine("memory tree: refresh requested");
          await provider.refreshCounts();
          provider.refresh();
          await new Promise((resolve) => setTimeout(resolve, 400));
          api.logLine(`memory tree: refresh cycle complete in ${Date.now() - t0}ms`);
        },
      );
    }),
    vscode.commands.registerCommand("ibis.memory.search", async () => {
      const query = await vscode.window.showInputBox({
        title: "Ibis Assistant: Search Memory",
        prompt: "Semantic query over typed memory",
        placeHolder: "e.g. why we vendor ide-host at package time",
      });
      if (!query || !query.trim()) {
        return;
      }
      await provider.search(query.trim());
    }),
    vscode.commands.registerCommand(
      "ibis.memory.openDetail",
      (entry) => openMemoryDetail(api, host, entry),
    ),
  );
  // The detail provider must register before any optional-API call in this
  // function: a throw above it would leave every detail open unresolvable.
  registerMemoryDetailProvider(context);
  // Refresh on focus (F4 §A.4/A.5): re-deriving kind badges and expanded
  // parents costs metadata reads only; search roots are never re-run.
  subscribeTreeViewVisibility(context, (event) => {
    if (event && event.viewId === "ibis.memoryExplorer" && event.visible) {
      provider.refreshOnFocus().catch(() => {});
    }
  });
  // Preload the kind counts at activation (owner decision 03/11): the
  // badges are visible on a virgin tree before any expansion, so collapsed
  // and virgin kinds behave the same way. applyStatusFilter also restores
  // the persisted `all` badge (F4 §A.2).
  applyStatusFilter().catch(() => {});
  return { provider, treeView };
}

/**
 * Inline curation menu (F4 §A.4): context-menu actions on entry rows of both
 * views. Every action toasts the compact result and logs the full tool
 * output; governance errors surface verbatim (the runtime is the authority).
 *
 * Git-owned claims (`store: "git"`, ownerless rows) are rejected by the
 * runtime on mutating calls ("repo is SoT") — `memory_list` does not project
 * the store marker, so the menu relies on the runtime message instead of a
 * pre-disabled item (recorded residual in the F4-A4 queue entry).
 * @param {vscode.ExtensionContext} context
 * @param {{ getConfig: () => vscode.WorkspaceConfiguration,
 *           resolveBackend: (host: any, cfg: vscode.WorkspaceConfiguration) => Promise<any>,
 *           logLine: (message: string) => void }} api
 * @param {Record<string, any>} host
 */
function registerCurationMenu(context, api, host) {
  /**
   * @param {Record<string, any>} memory
   * @param {string} tool
   * @param {Record<string, unknown>} args
   */
  async function callTool(memory, tool, args) {
    const cfg = api.getConfig();
    const t0 = Date.now();
    const backend = await api.resolveBackend(host, cfg);
    const text = await host.callMcpTool(backend, tool, args);
    api.logLine(`memory curation: ${tool} ${memory.id} in ${Date.now() - t0}ms: ${text}`);
    return text;
  }

  function shortError(err) {
    return String(err && err.message ? err.message : err)
      .replace(/\s+/g, " ")
      .slice(0, 200);
  }

  async function refreshTrees() {
    await Promise.resolve(vscode.commands.executeCommand("ibis.memory.refresh")).catch(() => {});
  }

  /** Share (F4 §A.4): promote to team — low risk, no confirmation. */
  async function shareMemory(memory) {
    await callTool(memory, "memory_share", { id: memory.id, visibility: "team" });
    vscode.window.showInformationMessage(
      `Ibis: shared "${memory.title || memory.id}" to team visibility`,
    );
    await refreshTrees();
  }

  /** Archive: confirm, then `memory_update status=archived`. */
  async function archiveMemory(memory) {
    const title = memory.title || memory.id;
    const pick = await vscode.window.showWarningMessage(
      `Archive "${title}"? It will be marked archived (history and edges retained).`,
      { modal: true },
      "Archive",
    );
    if (pick !== "Archive") {
      return;
    }
    await callTool(memory, "memory_update", { id: memory.id, status: "archived" });
    vscode.window.showInformationMessage(`Ibis: archived "${title}"`);
    await refreshTrees();
  }

  /**
   * WQ-12 T1.3 review accept: `memory_review(action=accept)` records the
   * reviewer + optional note and promotes the pending row to accepted.
   */
  async function acceptPendingMemory(memory) {
    const title = memory.title || memory.id;
    const note = await vscode.window.showInputBox({
      title: "Ibis Assistant: Accept Pending Memory",
      prompt: "Reviewer note (optional) — recorded at details.review_note",
      ignoreFocusOut: true,
    });
    if (note === undefined) {
      return;
    }
    const pick = await vscode.window.showWarningMessage(
      `Accept "${title}" as durable current memory? It becomes visible to the default read paths.`,
      { modal: true },
      "Accept",
    );
    if (pick !== "Accept") {
      return;
    }
    await callTool(memory, "memory_review", {
      action: "accept",
      id: memory.id,
      note: note.trim(),
    });
    vscode.window.showInformationMessage(`Ibis: accepted "${title}"`);
    await refreshTrees();
  }

  /**
   * WQ-12 T1.3 review archive: `memory_review(action=archive)` marks the
   * pending row rejected/archived; history and edges are retained.
   */
  async function archivePendingMemory(memory) {
    const title = memory.title || memory.id;
    const note = await vscode.window.showInputBox({
      title: "Ibis Assistant: Archive Pending Memory",
      prompt: "Reviewer note (optional) — recorded at details.review_note",
      ignoreFocusOut: true,
    });
    if (note === undefined) {
      return;
    }
    const pick = await vscode.window.showWarningMessage(
      `Archive "${title}"? It leaves the review queue as rejected (history retained).`,
      { modal: true },
      "Archive",
    );
    if (pick !== "Archive") {
      return;
    }
    await callTool(memory, "memory_review", {
      action: "archive",
      id: memory.id,
      note: note.trim(),
    });
    vscode.window.showInformationMessage(`Ibis: archived pending "${title}"`);
    await refreshTrees();
  }

  /**
   * Supersede: a new memory (kind/visibility prefilled, title + content via
   * input boxes) replaces this one through the `supersedes` edge — the
   * governance route for rows the caller cannot write.
   */
  async function supersedeMemory(memory) {
    const title = await vscode.window.showInputBox({
      title: "Ibis Assistant: Supersede Memory",
      prompt: `New title (kind ${memory.kind || "fact"}, visibility ${
        memory.visibility || "team"
      } prefilled)`,
      value: memory.title || "",
      ignoreFocusOut: true,
    });
    if (title === undefined) {
      return;
    }
    const content = await vscode.window.showInputBox({
      title: "Ibis Assistant: Supersede Memory",
      prompt: "New full content — the replaced memory is marked superseded",
      placeHolder: "What replaces it?",
      ignoreFocusOut: true,
    });
    if (!content || !content.trim()) {
      return;
    }
    const pick = await vscode.window.showWarningMessage(
      `Supersede "${memory.title || memory.id}" with a new ${
        memory.kind || "fact"
      } memory?`,
      { modal: true },
      "Supersede",
    );
    if (pick !== "Supersede") {
      return;
    }
    const text = await callTool(memory, "memory_add", {
      kind: memory.kind || "fact",
      title: title.trim(),
      content: content.trim(),
      visibility: memory.visibility || "team",
      supersedes: memory.id,
    });
    const created = parseToolResult(text);
    vscode.window.showInformationMessage(
      `Ibis: superseded "${memory.title || memory.id}" with ${created && created.id ? created.id : "new memory"}`,
    );
    await refreshTrees();
  }

  /** Update content: owner-only at the menu; re-embeds on write. */
  async function updateMemoryContent(memory) {
    const title = memory.title || memory.id;
    const content = await vscode.window.showInputBox({
      title: "Ibis Assistant: Update Memory Content",
      prompt: "New full content (the memory is re-embedded)",
      value: String(memory.content || ""),
      ignoreFocusOut: true,
    });
    if (content === undefined || !content.trim()) {
      return;
    }
    const pick = await vscode.window.showWarningMessage(
      `Update the content of "${title}"? The new text replaces it and re-embeds.`,
      { modal: true },
      "Update",
    );
    if (pick !== "Update") {
      return;
    }
    try {
      await callTool(memory, "memory_update", { id: memory.id, content: content.trim() });
      vscode.window.showInformationMessage(`Ibis: updated "${title}"`);
      await refreshTrees();
    } catch (err) {
      const message = String(err && err.message ? err.message : err);
      api.logLine(`memory curation: memory_update ${memory.id} failed: ${message}`);
      const governance =
        /supersede|immutable|repo is SoT|writable only by owner/i.test(message);
      const detail = governance
        ? "The runtime rejected the update — supersede it instead."
        : shortError(err);
      const retry = await vscode.window.showErrorMessage(
        `Ibis update failed: ${detail}`,
        governance ? "Create a superseding memory instead" : undefined,
      );
      if (retry === "Create a superseding memory instead") {
        await supersedeMemory(memory);
      }
    }
  }

  /**
   * Menu wrapper: `view/item/context` hands over the TreeItem of the row
   * (the Memory view entry rows) — the curation payload rides
   * on `item.ibisMemory`.
   * @param {(memory: Record<string, any>) => Promise<void>} action
   */
  function contextAction(action) {
    return async (item) => {
      const memory = item && (item.ibisMemory || (item.data && item.data.memory));
      if (!memory || !memory.id) {
        return;
      }
      try {
        await action(memory);
      } catch (err) {
        api.logLine(`memory curation failed: ${shortError(err)}`);
        await vscode.window.showErrorMessage(`Ibis curation failed: ${shortError(err)}`);
      }
    };
  }

  context.subscriptions.push(
    vscode.commands.registerCommand("ibis.memory.share", contextAction(shareMemory)),
    vscode.commands.registerCommand("ibis.memory.archive", contextAction(archiveMemory)),
    vscode.commands.registerCommand("ibis.memory.supersede", contextAction(supersedeMemory)),
    vscode.commands.registerCommand(
      "ibis.memory.reviewAccept",
      contextAction(acceptPendingMemory),
    ),
    vscode.commands.registerCommand(
      "ibis.memory.reviewArchive",
      contextAction(archivePendingMemory),
    ),
    vscode.commands.registerCommand(
      "ibis.memory.updateContent",
      contextAction(updateMemoryContent),
    ),
  );
}

module.exports = {
  registerMemoryTree,
  registerCurationMenu,
  configuredActor,
  MEMORY_KINDS,
};
