"use strict";

/**
 * WQ-14 T2.2 pure helpers for the VS Code health status bar and report.
 * Kept dependency-free so `node --test health.test.js` exercises them without
 * the VS Code runtime.
 */

const STATUS_RANK = { ok: 0, degraded: 1, error: 2 };

/**
 * Derive the authenticated health report URL from the existing MCP endpoint
 * (`ibis.runtime.mcpUrl` / `IBIS_MCP_URL`). The extension never hard-codes a
 * localhost port here: the MCP URL is the single base-URL source.
 * `.../mcp` -> `.../api/v1/health/report`.
 * @param {string | undefined} mcpUrl
 * @returns {string | null}
 */
function healthReportUrl(mcpUrl) {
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
  return `${url.origin}${path}/api/v1/health/report`;
}

/**
 * Worst severity across the snapshot status and its open advice.
 * `disabled` wins because the collector is off.
 * @param {Record<string, any> | null | undefined} report
 * @returns {"ok" | "degraded" | "error" | "disabled"}
 */
function worstHealthStatus(report) {
  if (!report) return "disabled";
  if (report.status === "disabled") return "disabled";
  let worst =
    report.status === "error" ? "error" : report.status === "degraded" ? "degraded" : "ok";
  for (const advice of report.advice || []) {
    if (advice.severity === "error") return "error";
    if (advice.severity === "warn" && worst === "ok") worst = "degraded";
  }
  return worst;
}

/** @param {Record<string, any> | null | undefined} report */
function adviceCount(report) {
  return Array.isArray(report && report.advice) ? report.advice.length : 0;
}

/** Codicon name for a status bar item. */
function statusIcon(status) {
  switch (status) {
    case "ok":
      return "pass-filled";
    case "degraded":
      return "warning";
    case "error":
      return "error";
    default:
      return "circle-slash";
  }
}

/** @param {Record<string, any>} report */
function metricValue(report, name) {
  const samples = Object.values(report.sections || {}).flat();
  const sample = samples.find((item) => item.name === name);
  return sample ? Number(sample.value) : null;
}

/** @param {number | null | undefined} value @param {string} unit */
function formatNumber(value, unit) {
  if (value === null || value === undefined || Number.isNaN(value)) return "n/a";
  if (unit === "bytes") {
    const units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let size = value;
    let index = 0;
    while (size >= 1024 && index < units.length - 1) {
      size /= 1024;
      index += 1;
    }
    return `${size.toFixed(index === 0 ? 0 : 1)} ${units[index]}`;
  }
  if (unit === "ratio") return `${(value * 100).toFixed(1)}%`;
  if (unit === "ms") return `${value.toFixed(1)} ms`;
  if (unit === "usd") return `$${value.toFixed(2)}`;
  return Number.isInteger(value) ? String(value) : value.toFixed(2);
}

/**
 * Human-readable summary rows (label + value), using `report.summary` when
 * present and falling back to the typed sections.
 * @param {Record<string, any>} report
 * @returns {string[]}
 */
function summaryLines(report) {
  const summary = report.summary || {};
  const db = summary.db_latency_ms ?? metricValue(report, "runtime.db.latency_ms");
  const memory = summary.memory_current ?? metricValue(report, "memory.current.count");
  const pending = summary.pending_review ?? metricValue(report, "memory.pending_review.count");
  const aiCalls = summary.ai_calls ?? metricValue(report, "ai.calls.count");
  const aiErrors = summary.ai_errors_ratio ?? metricValue(report, "ai.errors.ratio");
  const queued = summary.tasks_queued ?? metricValue(report, "runtime.tasks.queued");
  const running = summary.tasks_running ?? metricValue(report, "runtime.tasks.running");
  const failed = summary.tasks_failed ?? metricValue(report, "runtime.tasks.failed");
  const storage = summary.storage_db_bytes ?? metricValue(report, "storage.db.bytes");
  const lines = [
    `DB latency: ${formatNumber(db, "ms")}`,
    `Memory current: ${formatNumber(memory, "count")}`,
    `Pending review: ${formatNumber(pending, "count")}`,
    `AI calls: ${formatNumber(aiCalls, "count")}`,
    `AI errors: ${formatNumber(aiErrors, "ratio")}`,
    `Tasks queued/running/failed: ${formatNumber(queued, "count")} / ${formatNumber(running, "count")} / ${formatNumber(failed, "count")}`,
    `DB size: ${formatNumber(storage, "bytes")}`,
    `Advice open: ${adviceCount(report)}`,
  ];
  return lines;
}

/** @param {Record<string, any>} advice */
function adviceActionLabel(advice) {
  const action = advice && advice.action;
  if (!action) return "";
  let label = action.tool || action.command || action.kind || "";
  const args = Object.entries(action.args || {});
  if (args.length) {
    label += `(${args.map(([key, value]) => `${key}=${value}`).join(", ")})`;
  }
  return label;
}

/**
 * Full report text for the output channel / quick-pick detail.
 * @param {Record<string, any>} report
 * @returns {string}
 */
function formatHealthReport(report) {
  if (!report) return "HEALTH unavailable";
  const status = worstHealthStatus(report);
  const lines = [];
  lines.push(
    `HEALTH ${status} · ${report.generated_at || "never"} · ${report.scope || "global"}${
      report.project ? ` / ${report.project}` : ""
    } · role ${report.role || "n/a"} · v${report.version || "n/a"} · uptime ${
      report.uptime_secs || 0
    }s`,
  );
  if (report.enabled === false) {
    lines.push("health.enabled=false: collector and probes are disabled");
  }
  if (report.advice_enabled === false) {
    lines.push("health.advice.mode=off: advice is hidden");
  }
  lines.push("", "SUMMARY");
  for (const line of summaryLines(report)) lines.push(`  ${line}`);
  const advice = report.advice || [];
  if (advice.length) {
    lines.push("", `ADVICE (${advice.length})`);
    for (const item of advice) {
      lines.push(`  [${item.severity}] ${item.rule}: ${item.message}`);
      const action = adviceActionLabel(item);
      if (action) lines.push(`    action: ${action}`);
      const evidence = Object.entries(item.evidence || {})
        .map(([metric, value]) => `${metric}=${value}`)
        .join(", ");
      if (evidence) lines.push(`    evidence: ${evidence}`);
      if (item.note) lines.push(`    note: ${item.note}`);
    }
  }
  if (report.warnings && report.warnings.length) {
    lines.push("", "WARNINGS");
    for (const warning of report.warnings) lines.push(`  ${warning}`);
  }
  return lines.join("\n");
}

module.exports = {
  healthReportUrl,
  worstHealthStatus,
  adviceCount,
  statusIcon,
  summaryLines,
  formatHealthReport,
  adviceActionLabel,
  STATUS_RANK,
};
