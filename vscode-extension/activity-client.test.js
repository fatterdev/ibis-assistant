"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");

const {
  activityUrl,
  mergeEvent,
  summarize,
  parseSseBlock,
  clampLimit,
} = require("./activity-client");

test("activityUrl derives the API root from the MCP endpoint", () => {
  assert.equal(
    activityUrl("http://127.0.0.1:3030/mcp"),
    "http://127.0.0.1:3030/api/v1/activity",
  );
  assert.equal(
    activityUrl("http://127.0.0.1:3033/mcp/"),
    "http://127.0.0.1:3033/api/v1/activity",
  );
  assert.equal(
    activityUrl("https://team.example.com/ibis/mcp"),
    "https://team.example.com/ibis/api/v1/activity",
  );
  assert.equal(activityUrl(""), null);
  assert.equal(activityUrl("not a url"), null);
  assert.equal(activityUrl("stdio://ibis"), null);
});

test("mergeEvent replaces a running row with its terminal update", () => {
  const running = { id: "act_1", seq: 1, status: "running", title: "analyze" };
  const done = { id: "act_1", seq: 1, status: "ok", title: "analyze" };
  const other = { id: "act_2", seq: 2, status: "running", title: "reflect" };
  let events = mergeEvent([], running);
  events = mergeEvent(events, other);
  events = mergeEvent(events, done);
  assert.equal(events.length, 2);
  assert.equal(events.find((event) => event.id === "act_1").status, "ok");
});

test("mergeEvent keeps the seq order and the bounded window", () => {
  let events = [];
  for (let index = 1; index <= 5; index += 1) {
    events = mergeEvent(events, { id: `act_${index}`, seq: index, status: "ok" }, 3);
  }
  assert.deepEqual(
    events.map((event) => event.id),
    ["act_3", "act_4", "act_5"],
  );
});

test("summarize counts running, queued and failed events", () => {
  const summary = summarize([
    { status: "running", kind: "tool" },
    { status: "queued", kind: "task" },
    { status: "error", kind: "tool" },
    { status: "ok", kind: "memory" },
  ]);
  assert.equal(summary.running, 1);
  assert.equal(summary.queued, 1);
  assert.equal(summary.failed, 1);
  assert.equal(summary.total, 4);
});

test("parseSseBlock reads event, id and multi-line data", () => {
  const parsed = parseSseBlock(
    'event: activity\nid: 42\ndata: {"id":"act_1",\ndata: "status":"ok"}',
  );
  assert.equal(parsed.event, "activity");
  assert.equal(parsed.id, "42");
  assert.equal(parsed.data, '{"id":"act_1",\n"status":"ok"}');
  assert.equal(parseSseBlock(": keep-alive"), null);
  assert.equal(parseSseBlock(""), null);
});

test("clampLimit bounds the snapshot size", () => {
  assert.equal(clampLimit(0), 100);
  assert.equal(clampLimit(12), 12);
  assert.equal(clampLimit(9999), 500);
  assert.equal(clampLimit("nope"), 100);
});

test("synthetic spawn seqs never become the server since cursor", () => {
  const client = new (require("./activity-client").ActivityClient)({
    host: { callMcpTool: async () => "[]" },
    api: { getConfig: () => ({ get: (_key, fallback) => fallback }), resolveBackend: async () => ({ mode: "spawn" }), logLine: () => {} },
  });
  const first = client.nextSyntheticSeq();
  const second = client.nextSyntheticSeq();
  assert.ok(first > 1e12);
  assert.ok(second > first);
  assert.equal(client.lastSeq, 0);
});
