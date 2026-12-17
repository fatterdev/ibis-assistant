"use strict";

/**
 * WQ-12 F8: explicit VS Code session capture.
 *
 * VS Code has no stop hook, so the extension exposes
 * **Ibis Assistant: Capture Session**: it snapshots the workspace git state
 * (status, diff stat, recent commits) plus an optional operator summary and
 * sends it through MCP `capture_session_delta` as a synthetic digest. The
 * runtime applies the capture redaction/bounds and the consolidation loop
 * distills typed memories later; this command never invents a memory itself.
 *
 * Agent-driven capture is the other half: the chat instruction tells the agent
 * to call `capture_session_delta` at the end of a durable turn (or
 * `capture_observation` when no transcript exists).
 */

const { execFile } = require("node:child_process");
const { promisify } = require("node:util");
const vscode = require("vscode");

const execFileAsync = promisify(execFile);
const MAX_CAPTURE_CHARS = 6000;
const GIT_TIMEOUT_MS = 5000;

/**
 * Runs a git command in `cwd`, returning trimmed stdout or "" on any failure
 * (not a repo, git missing, timeout). Capture is best-effort by design.
 * @param {string} cwd
 * @param {string[]} args
 * @returns {Promise<string>}
 */
async function git(cwd, args) {
  try {
    const { stdout } = await execFileAsync("git", args, {
      cwd,
      timeout: GIT_TIMEOUT_MS,
      windowsHide: true,
      maxBuffer: 1024 * 1024,
    });
    return String(stdout || "").trim();
  } catch {
    return "";
  }
}

/**
 * @param {string} text
 * @param {number} max
 * @returns {string}
 */
function clip(text, max) {
  if (text.length <= max) return text;
  return `${text.slice(0, max)}\n… (truncated)`;
}

/**
 * Captures the current workspace state through `capture_session_delta`.
 * @param {object} host The ide-host module loaded by the extension.
 * @param {vscode.WorkspaceConfiguration} cfg
 * @param {(host: unknown, cfg: vscode.WorkspaceConfiguration) => Promise<unknown>} resolveBackend
 * @param {(line: string) => void} logLine
 */
async function captureSession(host, cfg, resolveBackend, logLine) {
  const folder = vscode.workspace.workspaceFolders && vscode.workspace.workspaceFolders[0];
  if (!folder) {
    vscode.window.showErrorMessage("Ibis Capture Session: open a workspace folder first.");
    return;
  }

  const summary = await vscode.window.showInputBox({
    prompt: "Optional session summary — what durable outcome should Ibis remember?",
    placeHolder: "e.g. Fixed the stale project-key path; no schema change",
    ignoreFocusOut: true,
  });
  if (summary === undefined) {
    return; // cancelled
  }

  const cwd = folder.uri.fsPath;
  const [status, diffStat, recent] = await Promise.all([
    git(cwd, ["status", "--porcelain"]),
    git(cwd, ["diff", "--stat"]),
    git(cwd, ["log", "--oneline", "-5"]),
  ]);

  const capturedAt = new Date().toISOString();
  const lines = [
    "VS Code session capture",
    `Workspace: ${folder.name} (${cwd})`,
    `Captured: ${capturedAt}`,
    `Summary: ${summary.trim() || "(none)"}`,
    "",
    "Git status (porcelain):",
    status || "(clean or not a git repository)",
    "",
    "Git diff --stat:",
    diffStat || "(none)",
    "",
    "Recent commits:",
    recent || "(none)",
  ];
  const digest = clip(lines.join("\n"), MAX_CAPTURE_CHARS);

  const backend = await resolveBackend(host, cfg);
  const actor = String(cfg.get("identity.actor", "")).trim() || String(process.env.IBIS_ACTOR || "").trim();
  const text = await host.callMcpTool(backend, "capture_session_delta", {
    project_name: folder.name,
    harness: "synthetic",
    session_id: `vscode-${Date.now()}`,
    digest,
    ...(actor ? { actor } : {}),
  });
  logLine(`capture_session_delta (vscode, ${folder.name}${actor ? `, actor=${actor}` : ""}): ${text}`);
  await vscode.commands.executeCommand("ibis.memory.refresh");
  vscode.window.showInformationMessage(`Ibis captured the session for ${folder.name}: ${text}`);
}

module.exports = { captureSession, MAX_CAPTURE_CHARS };
