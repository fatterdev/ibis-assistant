// WQ-15 follow-up — workspace repository detection and readiness.
//
// The Memory view's first question is "which repos are in this workspace, and
// does Ibis know them?". Detection is local (git rev-parse); presence and
// counts come from the runtime's read-only `/api/v1/workspace/repos` endpoint
// when attached over HTTP, with a `memory_list` fallback for spawn mode or an
// older runtime.

const { execFile } = require("child_process");
const path = require("path");
const vscode = require("vscode");
const { activityUrl } = require("./activity-client");

const GIT_TIMEOUT_MS = 4000;

/**
 * Runs one git command; any failure resolves to "" so a missing git, a
 * non-repo folder or a timeout never blocks the tree.
 * @param {string} cwd
 * @param {string[]} args
 * @returns {Promise<string>}
 */
function git(cwd, args) {
  return new Promise((resolve) => {
    execFile(
      "git",
      ["-C", cwd, ...args],
      { timeout: GIT_TIMEOUT_MS, windowsHide: true, maxBuffer: 256 * 1024 },
      (error, stdout) => {
        if (error) {
          resolve("");
          return;
        }
        resolve(String(stdout || "").trim());
      },
    );
  });
}

/**
 * Removes credentials from a remote URL before it reaches a tooltip.
 * @param {string} raw
 * @returns {string}
 */
function safeRemote(raw) {
  const value = String(raw || "").trim();
  if (!value) return "";
  try {
    const url = new URL(value);
    return `${url.host}${url.pathname}`.replace(/\/+$/, "");
  } catch {
    // scp-style git@host:path — keep the host/path but never a user token.
    return value.replace(/^[^@/]+@/, "").replace(/\.git$/, "");
  }
}

/**
 * One row per unique git root under the open workspace folders. A folder that
 * is inside a repo resolves to the repo root; a non-repo folder is kept with
 * `isGit: false` so "Scan code" can still index it.
 * @returns {Promise<Array<Record<string, any>>>}
 */
async function detectWorkspaceRepos() {
  const folders = vscode.workspace.workspaceFolders || [];
  const seen = new Map();
  for (const folder of folders) {
    const folderPath = folder.uri.fsPath;
    const inside = await git(folderPath, ["rev-parse", "--is-inside-work-tree"]);
    const isGit = inside === "true";
    const root = isGit
      ? (await git(folderPath, ["rev-parse", "--show-toplevel"])) || folderPath
      : folderPath;
    const key = path.resolve(root).toLowerCase();
    if (seen.has(key)) continue;
    const branch = isGit ? await git(root, ["rev-parse", "--abbrev-ref", "HEAD"]) : "";
    const head = isGit ? await git(root, ["rev-parse", "--short", "HEAD"]) : "";
    const origin = isGit
      ? safeRemote(await git(root, ["remote", "get-url", "origin"]))
      : "";
    const remoteName = origin
      ? origin.split("/").pop().replace(/\.git$/, "")
      : "";
    seen.set(key, {
      name: path.basename(root) || folder.name,
      folder: folder.name,
      path: root,
      relative: vscode.workspace.asRelativePath(root, false),
      branch,
      head,
      origin,
      remoteName,
      isGit,
    });
  }
  return [...seen.values()];
}

/**
 * Read-only runtime report for the given repo labels.
 * @param {Record<string, any>} backend
 * @param {string[]} names
 * @returns {Promise<Record<string, any> | null>}
 */
async function fetchWorkspaceReport(backend, keys) {
  if (!backend || backend.mode !== "http" || !backend.url) return null;
  const base = activityUrl(backend.url);
  if (!base) return null;
  const root = base.replace(/\/activity$/, "/workspace/repos");
  const unique = [
    ...new Set(
      keys
        .map((key) => String(key || "").trim().toLowerCase())
        .filter(Boolean),
    ),
  ];
  if (!unique.length) return null;
  const url = `${root}?projects=${encodeURIComponent(unique.join(","))}`;
  try {
    const res = await fetch(url, { signal: AbortSignal.timeout(4000) });
    if (!res.ok) return null;
    return await res.json();
  } catch {
    return null;
  }
}

/**
 * Counts memories through `memory_list` when the HTTP report is unavailable
 * (spawn mode or an older runtime). Bounded to the report's first page.
 * @param {Record<string, any>} host
 * @param {Record<string, any>} backend
 * @param {Array<Record<string, any>>} repos
 * @returns {Promise<Record<string, number>>}
 */
async function fallbackMemoryCounts(host, backend, repos) {
  const counts = {};
  await Promise.all(
    repos.map(async (repo) => {
      const candidates = [repo.name, repo.remoteName].filter(Boolean);
      let count = 0;
      for (const candidate of candidates) {
        try {
          const text = await host.callMcpTool(backend, "memory_list", {
            project_name: candidate,
            limit: 200,
            status: "current",
          });
          const parsed = JSON.parse(text);
          const rows = Array.isArray(parsed)
            ? parsed
            : parsed && Array.isArray(parsed.memories)
              ? parsed.memories
              : [];
          count = rows.length;
          if (count > 0) break;
        } catch {
          count = 0;
        }
      }
      counts[repo.name.toLowerCase()] = count;
    }),
  );
  return counts;
}

/**
 * Merges local git metadata with the runtime report. Every repo always gets
 * `in_ibis`, `memories` and `files` fields; `report` says which source answered.
 * @param {Record<string, any>} host
 * @param {Record<string, any>} backend
 * @param {Array<Record<string, any>>} repos
 * @returns {Promise<Array<Record<string, any>>>}
 */
async function enrichWorkspaceRepos(host, backend, repos) {
  if (!repos.length) return [];
  const keys = repos
    .flatMap((repo) => [repo.name, repo.remoteName, repo.folder])
    .filter(Boolean);
  const report = await fetchWorkspaceReport(backend, keys);
  if (report && Array.isArray(report.repos)) {
    const byAlias = new Map();
    for (const row of report.repos) {
      byAlias.set(String(row.name || "").toLowerCase(), row);
      for (const alias of row.aliases || []) {
        byAlias.set(String(alias || "").toLowerCase(), row);
      }
    }
    return repos.map((repo) => {
      const candidates = [repo.name, repo.remoteName, repo.folder]
        .filter(Boolean)
        .map((value) => String(value).toLowerCase());
      let row = null;
      for (const candidate of candidates) {
        const candidateRow = byAlias.get(candidate);
        if (candidateRow && candidateRow.in_ibis) {
          row = candidateRow;
          break;
        }
        if (!row) row = candidateRow || null;
      }
      return {
        ...repo,
        canonical: row && row.name ? row.name : "",
        in_ibis: Boolean(row && row.in_ibis),
        status: row && row.status ? row.status : "",
        memories: row && Number.isFinite(Number(row.memories)) ? Number(row.memories) : 0,
        files: row && Number.isFinite(Number(row.files)) ? Number(row.files) : 0,
        report: "runtime",
      };
    });
  }
  const counts = await fallbackMemoryCounts(host, backend, repos);
  return repos.map((repo) => {
    const memories = counts[repo.name.toLowerCase()] || 0;
    return {
      ...repo,
      in_ibis: memories > 0,
      status: "",
      memories,
      files: null,
      report: "memory_list",
    };
  });
}

/**
 * Human status for one repo row.
 * @param {Record<string, any>} repo
 * @returns {string}
 */
function workspaceRepoStatus(repo) {
  if (!repo) return "unknown";
  if (!repo.in_ibis) return "not in Ibis";
  const memories = Number(repo.memories) || 0;
  if (memories === 0) return "in Ibis · no memories";
  return `${memories} memories`;
}

module.exports = {
  detectWorkspaceRepos,
  enrichWorkspaceRepos,
  fetchWorkspaceReport,
  safeRemote,
  workspaceRepoStatus,
};
