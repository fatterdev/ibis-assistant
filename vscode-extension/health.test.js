"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");

const {
  healthReportUrl,
  worstHealthStatus,
  adviceCount,
  statusIcon,
  summaryLines,
  formatHealthReport,
} = require("./health");

test("healthReportUrl derives the report path from the MCP base URL", () => {
  assert.equal(
    healthReportUrl("http://127.0.0.1:3030/mcp"),
    "http://127.0.0.1:3030/api/v1/health/report",
  );
  assert.equal(
    healthReportUrl("http://127.0.0.1:3030/mcp/"),
    "http://127.0.0.1:3030/api/v1/health/report",
  );
  assert.equal(
    healthReportUrl("https://ibis.example.test:3443/base/mcp"),
    "https://ibis.example.test:3443/base/api/v1/health/report",
  );
  assert.equal(
    healthReportUrl("http://127.0.0.1:3030"),
    "http://127.0.0.1:3030/api/v1/health/report",
  );
  assert.equal(healthReportUrl(""), null);
  assert.equal(healthReportUrl("not a url"), null);
  assert.equal(healthReportUrl("ws://127.0.0.1:3030/mcp"), null);
});

test("worstHealthStatus upgrades on advice and respects disabled", () => {
  assert.equal(worstHealthStatus(null), "disabled");
  assert.equal(worstHealthStatus({ status: "disabled" }), "disabled");
  assert.equal(worstHealthStatus({ status: "ok" }), "ok");
  assert.equal(worstHealthStatus({ status: "degraded" }), "degraded");
  assert.equal(worstHealthStatus({ status: "error" }), "error");
  assert.equal(
    worstHealthStatus({ status: "ok", advice: [{ severity: "warn" }] }),
    "degraded",
  );
  assert.equal(
    worstHealthStatus({ status: "degraded", advice: [{ severity: "error" }] }),
    "error",
  );
  assert.equal(adviceCount({ advice: [{}, {}] }), 2);
  assert.equal(adviceCount({}), 0);
  assert.equal(statusIcon("ok"), "pass-filled");
  assert.equal(statusIcon("degraded"), "warning");
  assert.equal(statusIcon("error"), "error");
  assert.equal(statusIcon("disabled"), "circle-slash");
});

test("summaryLines uses summary and falls back to sections", () => {
  const fromSummary = summaryLines({
    summary: {
      db_latency_ms: 12.5,
      memory_current: 42,
      pending_review: 3,
      ai_calls: 10,
      ai_errors_ratio: 0.1,
      tasks_queued: 1,
      tasks_running: 2,
      tasks_failed: 0,
      storage_db_bytes: 2048,
    },
    advice: [{ severity: "warn" }],
  });
  assert.ok(fromSummary.includes("DB latency: 12.5 ms"));
  assert.ok(fromSummary.includes("AI errors: 10.0%"));
  assert.ok(fromSummary.includes("DB size: 2.0 KiB"));
  assert.ok(fromSummary.includes("Advice open: 1"));

  const fromSections = summaryLines({
    sections: {
      memory: [
        { name: "memory.current.count", value: 7 },
        { name: "memory.pending_review.count", value: 2 },
      ],
      runtime: [{ name: "runtime.db.latency_ms", value: 3.5 }],
    },
  });
  assert.ok(fromSections.includes("Memory current: 7"));
  assert.ok(fromSections.includes("Pending review: 2"));
  assert.ok(fromSections.includes("DB latency: 3.5 ms"));
});

test("formatHealthReport renders status, summary and advice", () => {
  const text = formatHealthReport({
    status: "degraded",
    generated_at: "2026-11-30T10:00:00Z",
    scope: "global",
    role: "all",
    version: "0.3.0",
    uptime_secs: 90,
    summary: { memory_current: 7 },
    advice: [
      {
        rule: "review_backlog",
        severity: "warn",
        message: "63 pending, oldest 21d",
        evidence: { "memory.pending_review.count": 63 },
        action: { tool: "memory_review", args: { action: "list" } },
        note: "checked",
      },
    ],
    warnings: ["database not connected"],
  });
  assert.ok(text.startsWith("HEALTH degraded"), text);
  assert.ok(text.includes("SUMMARY"));
  assert.ok(text.includes("[warn] review_backlog: 63 pending"));
  assert.ok(text.includes("action: memory_review(action=list)"));
  assert.ok(text.includes("evidence: memory.pending_review.count=63"));
  assert.ok(text.includes("note: checked"));
  assert.ok(text.includes("WARNINGS"));
  assert.ok(text.includes("database not connected"));
});
