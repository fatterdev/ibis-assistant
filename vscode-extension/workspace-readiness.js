"use strict";

/**
 * WQ-15 — workspace readiness for the Activity onboarding section.
 *
 * Detection is local (`workspace-repos.js`: git roots under the open folders);
 * presence, memory and file counts come from the runtime's read-only
 * `/api/v1/workspace/repos` endpoint with the `memory_list` fallback. The
 * section is shown while the project is new/unconfigured and hidden once every
 * repo is known and has memory — the decision moved it out of the Memory tree.
 */

const fs = require("node:fs");
const vscode = require("vscode");
const {
  detectWorkspaceRepos,
  enrichWorkspaceRepos,
  workspaceRepoStatus,
} = require("./workspace-repos");

class WorkspaceReadiness {
  /**
   * @param {Record<string, any>} host
   * @param {{ getConfig: () => vscode.WorkspaceConfiguration, resolveBackend: (host: any, cfg: vscode.WorkspaceConfiguration) => Promise<any>, logLine: (line: string) => void }} api
   */
  constructor(host, api) {
    this.host = host;
    this.api = api;
    /** @type {Array<Record<string, any>> | null} */
    this.repos = null;
    this.error = "";
    this.loadedAt = 0;
    this.loading = false;
  }

  /**
   * Re-derives the workspace report. Cached for 30 s; `force` is used by the
   * explicit Refresh and after a scan/import.
   * @param {boolean} [force]
   * @returns {Promise<void>}
   */
  async refresh(force = false) {
    if (this.loading) return;
    if (!force && this.repos !== null && Date.now() - this.loadedAt < 30_000) {
      return;
    }
    this.loading = true;
    try {
      const repos = await detectWorkspaceRepos();
      const cfg = this.api.getConfig();
      const backend = await this.api.resolveBackend(this.host, cfg);
      this.repos = await enrichWorkspaceRepos(this.host, backend, repos);
      this.error = "";
    } catch (err) {
      this.error = err && err.message ? err.message : String(err);
      this.api.logLine(`workspace readiness failed: ${this.error}`);
      if (this.repos === null) this.repos = [];
    } finally {
      this.loadedAt = Date.now();
      this.loading = false;
    }
  }

  /** @returns {{ repos: Array<Record<string, any>>, error: string, loading: boolean, needed: boolean, configured: boolean }} */
  state() {
    const repos = this.repos || [];
    const needed =
      Boolean(this.error) ||
      (repos.length > 0 &&
        repos.some(
          (repo) => !repo.in_ibis || Number(repo.memories || 0) === 0,
        ));
    return {
      repos,
      error: this.error,
      loading: this.loading,
      needed,
      configured: repos.length > 0 && !needed,
    };
  }

  /** @returns {Array<Record<string, any>>} */
  rows() {
    return this.repos || [];
  }

  /**
   * Picks a repo from the workspace report (quick pick for the commands).
   * @returns {Promise<Record<string, any> | null>}
   */
  async pickRepo() {
    await this.refresh(true);
    const repos = this.repos || [];
    if (!repos.length) {
      vscode.window.showInformationMessage(
        "Ibis: no workspace folder with a git root was found.",
      );
      return null;
    }
    if (repos.length === 1) return repos[0];
    const pick = await vscode.window.showQuickPick(
      repos.map((repo) => ({
        label: repo.name,
        description: workspaceRepoStatus(repo),
        detail: repo.relative || repo.path,
        repo,
      })),
      { title: "Ibis: Workspace Repository", placeHolder: "Choose a repository" },
    );
    return pick ? pick.repo : null;
  }

  /** @param {Record<string, any> | null} repo */
  async scan(repo) {
    if (!repo) return;
    await vscode.window.withProgress(
      {
        location: vscode.ProgressLocation.Notification,
        title: `Ibis: scanning ${repo.name}…`,
        cancellable: false,
      },
      async () => {
        const text = await this.callTool("ingest_code", { path: repo.path });
        this.api.logLine(
          `workspace scan ${repo.name}: ${String(text).slice(0, 400)}`,
        );
      },
    );
    await this.refresh(true);
    vscode.window.showInformationMessage(`Ibis: scan requested for ${repo.name}.`);
  }

  /** @param {Record<string, any> | null} repo */
  async importFrom(repo) {
    if (!repo) return;
    const picked = await vscode.window.showOpenDialog({
      canSelectMany: false,
      openLabel: "Import memories",
      filters: { JSON: ["json"] },
    });
    if (!picked || !picked.length) return;
    const raw = await fs.promises.readFile(picked[0].fsPath, "utf8");
    let parsed;
    try {
      parsed = JSON.parse(raw);
    } catch {
      throw new Error("The selected file is not valid JSON.");
    }
    if (!Array.isArray(parsed)) {
      throw new Error("The selected file must contain a JSON array of memories.");
    }
    const text = await this.callTool("memory_import", {
      project_name: repo.name,
      items_json: JSON.stringify(parsed),
      on_conflict: "skip",
    });
    this.api.logLine(`workspace import ${repo.name}: ${String(text).slice(0, 400)}`);
    await this.refresh(true);
    vscode.window.showInformationMessage(
      `Ibis: imported ${parsed.length} memories into ${repo.name}.`,
    );
  }

  /** @param {string} tool @param {Record<string, unknown>} args */
  async callTool(tool, args) {
    const cfg = this.api.getConfig();
    const backend = await this.api.resolveBackend(this.host, cfg);
    return this.host.callMcpTool(backend, tool, args);
  }
}

module.exports = { WorkspaceReadiness };
