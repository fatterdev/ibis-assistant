import { spawnSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";

// The contract is stable guidance. WQ-12 T1.4 adds a bounded team-only recall
// block from the CLI below it; the CLI owns selection/formatting, this file is
// only a runner + merge + cap.
export const CONTRACT = [
  "Ibis session contract:",
  "1. Call load_session_context ONCE for this project now, if you have not already.",
  "2. Do not call memory_* tools every turn; they are for durable facts only.",
  "3. Prefer the status skill / Ibis Assistant: Status command over settings_get or ticket_get_capabilities unless diagnosing.",
  "4. Prefer why_changed / analyze_blast_radius / ask_project before guessing about the codebase.",
].join("\n");

export const MAX_ADDITIONAL_CONTEXT = 6000;
export const RECALL_LIMIT = 5;
export const RECALL_MAX_CHARS = 2400;
export const RECALL_TIMEOUT_MS = 5000;

/** Build the bounded recall command. `IBIS_PROJECT` wins over the payload cwd. */
export function buildRecallArgs(cwd, env = process.env) {
  const project = String(env.IBIS_PROJECT || "").trim();
  const args = ["memory", "session", "--format", "text"];
  if (project) {
    args.push("--project", project);
  } else if (cwd) {
    args.push("--workspace", cwd);
  }
  args.push(
    "--limit",
    String(RECALL_LIMIT),
    "--max-chars",
    String(RECALL_MAX_CHARS),
    "--visibility",
    "team",
  );
  return args;
}

/** Merge contract + recall and cap by Unicode code points (never by bytes). */
export function mergeAdditionalContext(contract, recall, cap = MAX_ADDITIONAL_CONTEXT) {
  const text = [contract, recall]
    .map((part) => (typeof part === "string" ? part.trim() : ""))
    .filter(Boolean)
    .join("\n\n");
  const chars = Array.from(text);
  if (chars.length <= cap) {
    return text;
  }
  return chars.slice(0, cap).join("");
}

/**
 * Fail-open session start: a missing CLI, a daemon/DB/AI error, a timeout or a
 * malformed payload always yields the existing contract (or the contract plus
 * whatever recall the CLI managed to print).
 */
export function runSessionStart({ rawInput = "", env = process.env, spawn = spawnSync } = {}) {
  let payload = {};
  try {
    if (rawInput && rawInput.trim()) {
      payload = JSON.parse(rawInput);
    }
  } catch {
    payload = {};
  }
  const cwd =
    payload && typeof payload.cwd === "string" && payload.cwd.trim()
      ? payload.cwd.trim()
      : process.cwd();
  const bin = String(env.IBIS_BIN || "ibis").trim() || "ibis";
  let recall = "";
  try {
    const result = spawn(bin, buildRecallArgs(cwd, env), {
      encoding: "utf8",
      timeout: RECALL_TIMEOUT_MS,
      windowsHide: true,
      // The CLI resolves `config.json` from its cwd; run it in the workspace so
      // a custom daemon port still resolves. The plugin install dir does not
      // carry the project config.
      cwd: existsSync(cwd) ? cwd : undefined,
      stdio: ["ignore", "pipe", "ignore"],
    });
    if (result && result.status === 0 && typeof result.stdout === "string") {
      recall = result.stdout.trim();
    }
  } catch {
    recall = "";
  }
  return mergeAdditionalContext(CONTRACT, recall);
}

const invokedDirectly =
  process.argv[1] &&
  resolve(process.argv[1]).toLowerCase() ===
    fileURLToPath(import.meta.url).toLowerCase();

if (invokedDirectly) {
  // Drain the event payload from stdin (required before writing output).
  let rawInput = "";
  try {
    rawInput = readFileSync(0, "utf8");
  } catch {
    /* empty payload */
  }
  process.stdout.write(
    JSON.stringify({ additionalContext: runSessionStart({ rawInput }) }),
  );
}
