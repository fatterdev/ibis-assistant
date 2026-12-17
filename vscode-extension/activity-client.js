"use strict";

/**
 * WQ-15 — live activity client.
 *
 * The runtime exposes a content-free activity ring over HTTP:
 * `GET /api/v1/activity` (snapshot) and `GET /api/v1/activity/stream` (SSE).
 * This module keeps one connection per window, merges snapshot/stream events,
 * reconnects with backoff and falls back to polling (and, in `spawn` mode where
 * there is no HTTP listener, to `system_status` + recent `memory_list`).
 *
 * It is dependency-free except for the host API passed in by `extension.js`,
 * so `node --test activity-client.test.js` can exercise the pure helpers.
 */

const SNAPSHOT_LIMIT = 200;
const MAX_EVENTS = 300;
const POLL_MS = 2000;
const SPAWN_POLL_MS = 3000;
const RECONNECT_MIN_MS = 1000;
const RECONNECT_MAX_MS = 30000;

/**
 * Derive the activity endpoint from the MCP URL, mirroring
 * `healthReportUrl`: `.../mcp` -> `.../api/v1/activity`.
 * @param {string | undefined} mcpUrl
 * @returns {string | null}
 */
function activityUrl(mcpUrl) {
  const raw = String(mcpUrl || "").trim();
  if (!raw) return null;
  let url;
  try {
    url = new URL(raw);
  } catch {
    return null;
  }
  if (url.protocol !== "http:" && url.protocol !== "https:") return null;
  let path = url.pathname.replace(/\/+$/, "");
  if (path.endsWith("/mcp")) path = path.slice(0, -4);
  return `${url.origin}${path}/api/v1/activity`;
}

/** @param {number} value */
function clampLimit(value) {
  const n = Number(value);
  if (!Number.isFinite(n) || n <= 0) return 100;
  return Math.min(Math.floor(n), 500);
}

/**
 * Merge an incoming event into the list, keeping the last occurrence of each
 * id and the `seq` order. Terminal updates replace the running row in place.
 * @param {Array<Record<string, any>>} events
 * @param {Record<string, any>} incoming
 * @param {number} [max]
 * @returns {Array<Record<string, any>>}
 */
function mergeEvent(events, incoming, max = MAX_EVENTS) {
  if (!incoming || !incoming.id) return events;
  const next = events.filter((event) => event.id !== incoming.id);
  next.push(incoming);
  next.sort((a, b) => (Number(a.seq) || 0) - (Number(b.seq) || 0));
  if (next.length > max) {
    next.splice(0, next.length - max);
  }
  return next;
}

/**
 * The status bar / view summary.
 * @param {Array<Record<string, any>>} events
 * @returns {{ running: number, queued: number, failed: number, pendingReview: number, total: number }}
 */
function summarize(events) {
  const summary = { running: 0, queued: 0, failed: 0, total: events.length };
  const cutoff = Date.now() - 10 * 60 * 1000;
  for (const event of events) {
    if (event.status === "running") summary.running += 1;
    else if (event.status === "queued") summary.queued += 1;
    else if (event.status === "error") {
      const time = Date.parse(event.ts || "");
      if (!Number.isFinite(time) || time >= cutoff) summary.failed += 1;
    }
  }
  return summary;
}

/**
 * Parse one SSE block (`event:`/`id:`/`data:` lines) into an object.
 * @param {string} block
 * @returns {{ event: string, id: string, data: string } | null}
 */
function parseSseBlock(block) {
  const lines = String(block || "").split(/\r?\n/);
  let event = "message";
  let id = "";
  const data = [];
  for (const line of lines) {
    if (!line || line.startsWith(":")) continue;
    const separator = line.indexOf(":");
    const field = separator === -1 ? line : line.slice(0, separator);
    let value = separator === -1 ? "" : line.slice(separator + 1);
    if (value.startsWith(" ")) value = value.slice(1);
    if (field === "event") event = value;
    else if (field === "id") id = value;
    else if (field === "data") data.push(value);
  }
  if (!data.length) return null;
  return { event, id, data: data.join("\n") };
}

class ActivityClient {
  /**
   * @param {{ host: any, api: { getConfig: () => any, resolveBackend: (host: any, cfg: any) => Promise<any>, logLine: (message: string) => void }, onUpdate?: (state: any) => void, onStatus?: (status: any) => void }} options
   */
  constructor(options) {
    this.host = options.host;
    this.api = options.api;
    this.onUpdate = options.onUpdate || (() => {});
    this.onStatus = options.onStatus || (() => {});
    /** @type {Array<Record<string, any>>} */
    this.events = [];
    this.mode = "off";
    this.connected = false;
    this.lastError = "";
    this.lastSeq = 0;
    this.running = false;
    this.abort = null;
    this.timer = null;
    this.reconnectTimer = null;
    this.reconnectDelay = RECONNECT_MIN_MS;
    this.failures = 0;
    this.updateTimer = null;
    this.seenMemories = new Set();
    this.syntheticSeq = 0;
    this.spawnSeeded = false;
    this.visible = true;
    this.disposed = false;
  }

  /** @param {boolean} visible */
  setVisible(visible) {
    this.visible = visible;
  }

  getState() {
    const summary = summarize(this.events);
    return {
      mode: this.mode,
      connected: this.connected,
      lastError: this.lastError,
      events: this.events,
      summary,
      updatedAt: new Date().toISOString(),
    };
  }

  emitUpdate() {
    if (this.updateTimer) return;
    this.updateTimer = setTimeout(() => {
      this.updateTimer = null;
      const state = this.getState();
      try {
        this.onUpdate(state);
      } catch {
        /* the view must never break the client */
      }
      try {
        this.onStatus(state.summary);
      } catch {
        /* same */
      }
    }, 100);
  }

  async start() {
    this.disposed = false;
    this.stop(false);
    // A mode change starts from a clean snapshot: synthetic spawn seqs must
    // never become the server `since` cursor.
    this.events = [];
    this.lastSeq = 0;
    this.syntheticSeq = 0;
    this.spawnSeeded = false;
    const cfg = this.api.getConfig();
    if (!cfg.get("activity.enabled", true)) {
      this.mode = "off";
      this.connected = false;
      this.events = [];
      this.lastSeq = 0;
      this.emitUpdate();
      return;
    }
    let backend;
    try {
      backend = await this.api.resolveBackend(this.host, cfg);
    } catch (err) {
      this.lastError = err && err.message ? err.message : String(err);
      this.mode = "off";
      this.emitUpdate();
      return;
    }
    if (backend.mode === "http") {
      const base = activityUrl(backend.url);
      if (base) {
        this.mode = "sse";
        this.connectSse(base);
        return;
      }
    }
    // Spawn/stdio has no HTTP listener: poll the runtime tools instead.
    this.mode = "spawn";
    this.startSpawnPolling();
  }

  stop(emit = true) {
    this.running = false;
    if (this.abort) {
      try {
        this.abort.abort();
      } catch {
        /* ignore */
      }
      this.abort = null;
    }
    if (this.timer) {
      clearInterval(this.timer);
      this.timer = null;
    }
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    if (emit) {
      this.connected = false;
      this.emitUpdate();
    }
  }

  dispose() {
    this.disposed = true;
    this.stop(false);
    if (this.updateTimer) {
      clearTimeout(this.updateTimer);
      this.updateTimer = null;
    }
  }

  /** @param {string} base */
  async connectSse(base) {
    if (this.disposed) return;
    this.running = true;
    const controller = new AbortController();
    this.abort = controller;
    const url = `${base}/stream?limit=${SNAPSHOT_LIMIT}`;
    this.api.logLine(`activity: SSE connect ${url}`);
    try {
      const res = await fetch(url, {
        headers: { Accept: "text/event-stream" },
        signal: controller.signal,
      });
      if (!res.ok || !res.body) {
        throw new Error(`HTTP ${res.status} from ${url}`);
      }
      this.connected = true;
      this.failures = 0;
      this.reconnectDelay = RECONNECT_MIN_MS;
      this.lastError = "";
      this.emitUpdate();
      const reader = res.body.getReader();
      const decoder = new TextDecoder();
      let buffer = "";
      while (this.running) {
        const { value, done } = await reader.read();
        if (done) break;
        buffer += decoder.decode(value, { stream: true });
        buffer = buffer.replace(/\r\n/g, "\n");
        let index = buffer.indexOf("\n\n");
        while (index !== -1) {
          const block = buffer.slice(0, index);
          buffer = buffer.slice(index + 2);
          this.handleSseBlock(block);
          index = buffer.indexOf("\n\n");
        }
      }
      throw new Error("activity stream closed");
    } catch (err) {
      if (this.disposed || !this.running) return;
      const message = err && err.message ? err.message : String(err);
      this.lastError = message;
      this.connected = false;
      this.failures += 1;
      this.api.logLine(`activity: SSE error (${message})`);
      this.emitUpdate();
      if (this.failures >= 3) {
        // The stream is not usable (proxy, old runtime, auth): poll the
        // snapshot endpoint instead. Keep the same event store.
        this.mode = "poll";
        this.startPolling(base);
        return;
      }
      this.reconnectTimer = setTimeout(() => {
        this.reconnectTimer = null;
        this.connectSse(base);
      }, this.reconnectDelay);
      this.reconnectDelay = Math.min(this.reconnectDelay * 2, RECONNECT_MAX_MS);
    }
  }

  /** @param {string} block */
  handleSseBlock(block) {
    const parsed = parseSseBlock(block);
    if (!parsed) return;
    let payload;
    try {
      payload = JSON.parse(parsed.data);
    } catch {
      return;
    }
    if (parsed.event === "snapshot" || parsed.event === "resync") {
      const events = Array.isArray(payload) ? payload : payload.events || [];
      this.events = events
        .filter((event) => event && event.id)
        .sort((a, b) => (Number(a.seq) || 0) - (Number(b.seq) || 0))
        .slice(-MAX_EVENTS);
      this.lastSeq = this.events.reduce(
        (max, event) => Math.max(max, Number(event.seq) || 0),
        this.lastSeq,
      );
      this.emitUpdate();
      return;
    }
    if (parsed.event === "activity" && payload && payload.id) {
      this.events = mergeEvent(this.events, payload);
      this.lastSeq = Math.max(this.lastSeq, Number(payload.seq) || 0);
      this.emitUpdate();
    }
  }

  /** @param {string} base */
  startPolling(base) {
    if (this.timer) clearInterval(this.timer);
    this.running = true;
    const configured = Number(this.api.getConfig().get("activity.pollIntervalSecs", 2));
    const interval =
      Number.isFinite(configured) && configured >= 1
        ? Math.min(configured * 1000, 60000)
        : POLL_MS;
    const poll = async () => {
      if (this.disposed || !this.visible) return;
      try {
        const url = `${base}?limit=${SNAPSHOT_LIMIT}&since=${this.lastSeq}`;
        const res = await fetch(url, { signal: AbortSignal.timeout(4000) });
        if (!res.ok) throw new Error(`HTTP ${res.status}`);
        const payload = await res.json();
        const events = Array.isArray(payload) ? payload : payload.events || [];
        for (const event of events) {
          this.events = mergeEvent(this.events, event);
          this.lastSeq = Math.max(this.lastSeq, Number(event.seq) || 0);
        }
        this.connected = true;
        this.lastError = "";
        this.emitUpdate();
      } catch (err) {
        this.connected = false;
        this.lastError = err && err.message ? err.message : String(err);
        this.emitUpdate();
      }
    };
    poll();
    this.timer = setInterval(poll, interval);
  }

  /**
   * Spawn/stdio fallback: no HTTP listener. Poll `system_status` and recent
   * memories through MCP so the view still reflects new memory and running
   * task counts (per-action progress is daemon/attach only).
   */
  startSpawnPolling() {
    if (this.timer) clearInterval(this.timer);
    this.running = true;
    const configured = Number(this.api.getConfig().get("activity.pollIntervalSecs", 2));
    const interval =
      Number.isFinite(configured) && configured >= 1
        ? Math.max(3000, Math.min(configured * 1000, 60000))
        : SPAWN_POLL_MS;
    const poll = async () => {
      if (this.disposed || !this.visible) return;
      const cfg = this.api.getConfig();
      try {
        const backend = await this.api.resolveBackend(this.host, cfg);
        const statusText = await this.host.callMcpTool(backend, "system_status", {
          section: "summary",
          format: "json",
          limit: 5,
        });
        const status = JSON.parse(statusText);
        const summary = status.summary || {};
        const running = Number(summary.tasks_running || 0);
        const queued = Number(summary.tasks_queued || 0);
        if (running > 0 || queued > 0) {
          this.events = mergeEvent(this.events, {
            seq: this.nextSyntheticSeq(),
            id: "spawn-task-summary",
            ts: new Date().toISOString(),
            kind: "task",
            status: running > 0 ? "running" : "queued",
            title: "runtime tasks",
            message: `${running} running · ${queued} queued`,
            project: null,
            refs: {},
          });
        } else {
          this.events = this.events.filter((event) => event.id !== "spawn-task-summary");
        }
        const memoryText = await this.host.callMcpTool(backend, "memory_list", {
          limit: 20,
          status: "current",
        });
        const parsed = JSON.parse(memoryText);
        const rows = Array.isArray(parsed) ? parsed : parsed.results || [];
        if (!this.spawnSeeded) {
          // The first spawn poll is a baseline, not a burst of "new" rows.
          for (const memory of rows) {
            if (memory && memory.id) this.seenMemories.add(memory.id);
          }
          this.spawnSeeded = true;
        } else {
          for (const memory of rows) {
            if (!memory || !memory.id || this.seenMemories.has(memory.id)) continue;
            this.seenMemories.add(memory.id);
            this.events = mergeEvent(this.events, {
              seq: this.nextSyntheticSeq(),
              id: `spawn-memory-${memory.id}`,
              ts: memory.updated_at || new Date().toISOString(),
              kind: "memory",
              status: "ok",
              title: `${memory.kind || "memory"} · ${memory.title || memory.id}`,
              project: null,
              refs: { memory_id: memory.id },
            });
          }
        }
        this.connected = true;
        this.lastError = "";
        this.emitUpdate();
      } catch (err) {
        this.connected = false;
        this.lastError = err && err.message ? err.message : String(err);
        this.emitUpdate();
      }
    };
    poll();
    this.timer = setInterval(poll, interval);
  }

  nextSyntheticSeq() {
    this.syntheticSeq += 1;
    // Synthetic rows sort after server events but never feed `since`.
    return 1e12 + this.syntheticSeq;
  }

  async refresh() {
    if (this.mode === "off") {
      await this.start();
      return;
    }
    if (this.mode === "sse") {
      // Reconnect to get a fresh snapshot; the stream also stays live.
      this.stop(false);
      await this.start();
      return;
    }
    if (this.mode === "poll" || this.mode === "spawn") {
      this.stop(false);
      await this.start();
    }
  }

  /**
   * Cancels an E16 task behind an activity event.
   * @param {string} id
   * @returns {Promise<{ok: boolean, message?: string}>}
   */
  async cancel(id) {
    const event = this.events.find((item) => item.id === id);
    if (!event) return { ok: false, message: "activity not found" };
    const backend = await this.api.resolveBackend(this.host, this.api.getConfig());
    if (backend.mode !== "http") {
      return { ok: false, message: "cancel requires the daemon/attach backend" };
    }
    const base = activityUrl(backend.url);
    if (!base) return { ok: false, message: "no activity endpoint" };
    try {
      const res = await fetch(`${base}/${encodeURIComponent(id)}/cancel`, {
        method: "POST",
        signal: AbortSignal.timeout(5000),
      });
      if (!res.ok) {
        const text = await res.text();
        return { ok: false, message: text.slice(0, 300) };
      }
      return { ok: true };
    } catch (err) {
      return { ok: false, message: err && err.message ? err.message : String(err) };
    }
  }
}

module.exports = {
  ActivityClient,
  activityUrl,
  mergeEvent,
  summarize,
  parseSseBlock,
  clampLimit,
};
