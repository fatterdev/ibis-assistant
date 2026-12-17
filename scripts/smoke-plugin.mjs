#!/usr/bin/env node
/**
 * R3/R4 Parte A — plugin + VSIX packaging smoke (no VS Code required).
 *
 * Checks the Agent Plugins 1.0 scaffold, the hook scripts against the verified
 * Copilot hooks contract (sessionStart -> additionalContext; agentStop ->
 * decision control only), the VSIX contribution cross-references, and the
 * distribution manifests (server.json, marketplace.json, badges).
 *
 * Usage: node scripts/smoke-plugin.mjs [repoRoot]
 */

import { spawnSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const root = process.argv[2] || join(here, "..");
const pluginDir = join(root, "plugin");

let pass = 0;
let fail = 0;

function check(name, ok, detail = "") {
  if (ok) {
    pass += 1;
    console.log(`PASS | ${name}${detail ? ` | ${detail}` : ""}`);
  } else {
    fail += 1;
    console.log(`FAIL | ${name}${detail ? ` | ${detail}` : ""}`);
  }
}

function parseJson(file) {
  try {
    return JSON.parse(readFileSync(file, "utf8"));
  } catch (err) {
    return { __error: String(err && err.message ? err.message : err) };
  }
}

function runNode(script, payload, env = {}) {
  const res = spawnSync(process.execPath, [script], {
    input: JSON.stringify(payload),
    encoding: "utf8",
    timeout: 15_000,
    cwd: pluginDir,
    env: { ...process.env, ...env },
  });
  return res;
}

// ---------- plugin.json ----------
const pluginJson = parseJson(join(pluginDir, "plugin.json"));
check(
  "plugin.json parses with name ibis + schema",
  !pluginJson.__error && pluginJson.name === "ibis" &&
    String(pluginJson.$schema || "").includes("agent-plugins.org/schemas/1.0.0"),
  pluginJson.__error || `v${pluginJson.version}`,
);

// ---------- mcp.json ----------
const mcpJson = parseJson(join(pluginDir, "mcp.json"));
const ibisServer = mcpJson.mcpServers && mcpJson.mcpServers.ibis;
check(
  "mcp.json spawn contract (ibis -mode stdio -runtime-mode plugin)",
  !mcpJson.__error && ibisServer && ibisServer.command === "ibis" &&
    JSON.stringify(ibisServer.args) === JSON.stringify(["-mode", "stdio", "-runtime-mode", "plugin"]),
  mcpJson.__error || ibisServer ? "spawn ok" : "missing ibis server entry",
);

// ---------- skills ----------
const expectedSkills = ["usage", "readiness", "status", "remember", "set-working-state", "ibis-sync-copilot-memory"];
for (const skill of expectedSkills) {
  let body = "";
  try {
    body = readFileSync(join(pluginDir, "skills", skill, "SKILL.md"), "utf8");
  } catch {
    /* handled below */
  }
  const fmName = /^name:\s*(\S+)\s*$/m.exec(body || "");
  const hasDescription = /^description:\s*\S/m.test(body || "");
  check(
    `skill ${skill}: SKILL.md frontmatter`,
    Boolean(body) && fmName && fmName[1] === skill && hasDescription,
    fmName ? `name=${fmName[1]}` : "missing or malformed",
  );
}

// ---------- hooks ----------
const hooksJson = parseJson(join(pluginDir, "com.github.copilot", "hooks", "hooks.json"));
const sessionStartEntries = (hooksJson.hooks && hooksJson.hooks.sessionStart) || [];
const agentStopEntries = (hooksJson.hooks && hooksJson.hooks.agentStop) || [];
check(
  "hooks.json: sessionStart command + one-line agentStop capture",
  !hooksJson.__error && sessionStartEntries.length === 1 && agentStopEntries.length === 1 &&
    sessionStartEntries[0].command.includes("${PLUGIN_ROOT}") &&
    agentStopEntries[0].command === "ibis hook copilot" &&
    typeof sessionStartEntries[0].timeoutSec === "number" &&
    typeof agentStopEntries[0].timeoutSec === "number",
  hooksJson.__error || "v1 contract ok",
);
check(
  "agent-stop.mjs removed: capture is the CLI, no JS logic in the hook",
  !existsSync(join(pluginDir, "com.github.copilot", "scripts", "agent-stop.mjs")),
  "one-line hook: ibis hook copilot",
);

// ---------- hook scripts (verified Copilot contract) ----------
const sessionStart = runNode(
  join(pluginDir, "com.github.copilot", "scripts", "session-start.mjs"),
  { sessionId: "s1", cwd: root, source: "startup", timestamp: Date.now() },
  // Deterministic fail-open: no real daemon/CLI dependency in the smoke.
  { IBIS_BIN: "ibis-wq12-t14-missing" },
);
let sessionOut = null;
try {
  sessionOut = JSON.parse(sessionStart.stdout || "{}");
} catch {
  /* parse fail */
}
check(
  "session-start.mjs: emits non-empty additionalContext (only consumed output)",
  sessionStart.status === 0 && typeof sessionOut.additionalContext === "string" &&
    sessionOut.additionalContext.includes("load_session_context"),
  sessionOut.additionalContext ? `${sessionOut.additionalContext.length} chars` : sessionStart.stderr,
);
check(
  "session-start.mjs: missing CLI fails open within the context cap",
  sessionStart.status === 0 && typeof sessionOut.additionalContext === "string" &&
    Array.from(sessionOut.additionalContext).length <= 6000,
  `${Array.from(sessionOut.additionalContext || "").length} chars`,
);

const sessionStartModule = await import(
  pathToFileURL(join(pluginDir, "com.github.copilot", "scripts", "session-start.mjs")).href
);
const recallArgs = sessionStartModule.buildRecallArgs("C:\\work\\demo", {});
check(
  "session-start.mjs: recall command is bounded team-only (text, limit 5, 2400 chars)",
  recallArgs.includes("--format") && recallArgs.includes("text") &&
    recallArgs.includes("--workspace") && recallArgs.includes("--visibility") &&
    recallArgs.includes("team") && recallArgs.includes("--limit") &&
    recallArgs.includes("5") && recallArgs.includes("--max-chars") &&
    recallArgs.includes("2400"),
  recallArgs.join(" "),
);
const projectArgs = sessionStartModule.buildRecallArgs("ignored", { IBIS_PROJECT: "Demo" });
check(
  "session-start.mjs: IBIS_PROJECT wins over the payload cwd",
  projectArgs.includes("--project") && projectArgs.includes("Demo") &&
    !projectArgs.includes("--workspace"),
  projectArgs.join(" "),
);
const mergedContext = sessionStartModule.mergeAdditionalContext(
  sessionStartModule.CONTRACT,
  "x".repeat(10_000),
  6000,
);
check(
  "session-start.mjs: merged additionalContext is capped by code points",
  Array.from(mergedContext).length === 6000 &&
    mergedContext.startsWith("Ibis session contract:"),
  `${Array.from(mergedContext).length} chars`,
);

// ---------- other harness hooks ----------
const cursorHooks = parseJson(join(root, "cursor-plugin", "hooks", "hooks.json"));
check(
  "cursor hooks: stop is the one-line capture command",
  !cursorHooks.__error && cursorHooks.hooks && cursorHooks.hooks.stop &&
    cursorHooks.hooks.stop.length === 1 &&
    cursorHooks.hooks.stop[0].type === "command" &&
    cursorHooks.hooks.stop[0].command === "ibis hook cursor",
  cursorHooks.__error || "ibis hook cursor",
);
const cursorSessionStart = (cursorHooks.hooks && cursorHooks.hooks.sessionStart) || [];
const cursorRecall = cursorSessionStart.find((entry) => entry.type === "command");
check(
  "cursor hooks: sessionStart command injects bounded team recall",
  Boolean(cursorRecall) &&
    cursorRecall.command.includes("ibis memory session --format cursor --hook-payload") &&
    cursorRecall.command.includes("--limit 5") &&
    cursorRecall.command.includes("--max-chars 2400") &&
    cursorRecall.command.includes("--visibility team") &&
    typeof cursorRecall.timeout === "number",
  cursorRecall ? cursorRecall.command : "missing command entry",
);
check(
  "cursor hooks: sessionStart prompt fallback retained",
  cursorSessionStart.some(
    (entry) => entry.type === "prompt" &&
      String(entry.prompt || "").includes("load_session_context"),
  ),
  `${cursorSessionStart.length} sessionStart entries`,
);
const claudeHooks = parseJson(join(root, "claude-plugin", "hooks", "hooks.json"));
check(
  "claude-code hooks: Stop is the one-line capture command",
  !claudeHooks.__error && claudeHooks.hooks && claudeHooks.hooks.Stop &&
    claudeHooks.hooks.Stop.length === 1 &&
    claudeHooks.hooks.Stop[0].command === "ibis hook claude-code",
  claudeHooks.__error || "ibis hook claude-code",
);
check(
  "opencode plugin: session.idle capture plugin exists",
  existsSync(join(root, "opencode-plugin", "ibis-capture.js")),
  "opencode-plugin/ibis-capture.js",
);

// WQ-9: the dynamics plugin is plain ESM; parse it and verify every hook is
// wired. `node --check` only parses (it never loads the plugin or the CLI).
const dynamicsPluginPath = join(root, "opencode-plugin", "ibis-dynamics.js");
let dynamicsSource = "";
try {
  dynamicsSource = readFileSync(dynamicsPluginPath, "utf8");
} catch {
  /* below */
}
const dynamicsParse = spawnSync(
  process.execPath,
  ["--check", dynamicsPluginPath],
  { encoding: "utf8", timeout: 15_000, cwd: root },
);
const dynamicsHooks = [
  "experimental.chat.system.transform",
  "tool.execute.after",
  "session.idle",
  "experimental.session.compacting",
];
const missingDynamicsHooks = dynamicsHooks.filter(
  (hook) => !dynamicsSource.includes(hook),
);
check(
  "opencode plugin: dynamics plugin exists and parses with node --check",
  Boolean(dynamicsSource) && dynamicsParse.status === 0,
  dynamicsParse.status === 0
    ? "node --check ok"
    : (dynamicsParse.stderr || dynamicsParse.error?.message || "missing").trim(),
);
check(
  "opencode plugin: dynamics plugin wires recall, telemetry, capture and compaction",
  missingDynamicsHooks.length === 0,
  missingDynamicsHooks.length
    ? `missing: ${missingDynamicsHooks.join(", ")}`
    : dynamicsHooks.join(", "),
);

// ---------- agents ----------
for (const [file, expectReadonly] of [
  ["ibis-forensics.agent.md", true],
  ["ibis-curator.agent.md", false],
]) {
  let body = "";
  try {
    body = readFileSync(join(pluginDir, "com.github.copilot", "agents", file), "utf8");
  } catch {
    /* below */
  }
  const fmName = /^name:\s*(\S+)\s*$/m.exec(body || "");
  const tools = (body || "").split(/^tools:\s*$/m)[1] || "";
  const mutating = /\b(memory_add|memory_update|memory_delete|ingest_code|settings_apply)\b/.test(tools);
  check(
    `agent ${file}: frontmatter name + tools ${expectReadonly ? "all read-only" : "(curator may mutate)"}`,
    Boolean(body) && fmName && tools.trim().length > 0 && (expectReadonly ? !mutating : true),
    fmName ? `name=${fmName[1]}` : "missing",
  );
}

// ---------- automations ----------
// WQ-12 T1.5: the automations must capture/distill, not report only, and may
// only reference MCP tools that exist in the registry.
const registrySource = readFileSync(
  join(root, "crates", "ibis-server", "src", "registry.rs"),
  "utf8",
);
const toolNames = new Set(
  [...registrySource.matchAll(/\bname:\s*"([a-z0-9_]+)"/g)].map((m) => m[1]),
);
const reportOnly = /Do not create memories automatically|only report|Do not create new memories/i;
const automationContracts = {
  "nightly-ingest": {
    required: [
      "ingest_code",
      "analyze_logs",
      "memory_consolidate",
      "memory_promote",
      "memory_review",
      "memory_list",
    ],
  },
  "weekly-consolidate": {
    required: [
      "memory_list",
      "memory_search",
      "memory_consolidate",
      "memory_promote",
      "memory_review",
      "optimize_knowledge",
    ],
  },
};
for (const [automation, contract] of Object.entries(automationContracts)) {
  let body = "";
  try {
    body = readFileSync(join(pluginDir, "automations", `${automation}.automation.md`), "utf8");
  } catch {
    /* below */
  }
  const ok = /^id:\s*nightly-ingest|^id:\s*weekly-consolidate/m.test(body || "") &&
    /kind:\s*cron/.test(body || "") && /expression:\s*"/.test(body || "");
  check(`automation ${automation}: id + cron schedule frontmatter`, Boolean(body) && ok);
  const calls = [...(body || "").matchAll(/`([a-z][a-z0-9_]*)\(/g)].map((m) => m[1]);
  const unknown = [...new Set(calls)].filter((name) => !toolNames.has(name));
  check(
    `automation ${automation}: captures/distills with existing MCP tools`,
    Boolean(body) && contract.required.every((tool) => body.includes(tool)) &&
      unknown.length === 0,
    unknown.length ? `unknown: ${unknown.join(",")}` : contract.required.join(","),
  );
  check(
    `automation ${automation}: no report-only instruction`,
    Boolean(body) && !reportOnly.test(body),
  );
}

// ---------- operational docs (WQ-12 T1.5) ----------
const operationalDocs = [
  "README.md",
  "docs/memory_layer.md",
  "docs/ide-integrations.md",
  "vscode-extension/README.md",
  "plugin/README.md",
  "plugin/STATUS.md",
];
for (const doc of operationalDocs) {
  let body = "";
  try {
    body = readFileSync(join(root, doc), "utf8");
  } catch {
    /* below */
  }
  const missing = [];
  for (const match of (body || "").matchAll(/\]\(([^)\s]+)(?:\s+"[^"]*")?\)/g)) {
    const target = match[1];
    if (/^(https?:|mailto:|vscode:|#)/i.test(target)) continue;
    const clean = target.split("#")[0];
    if (!clean) continue;
    if (!existsSync(resolve(dirname(join(root, doc)), decodeURI(clean)))) {
      missing.push(target);
    }
  }
  check(
    `docs ${doc}: relative links resolve`,
    Boolean(body) && missing.length === 0,
    missing.join(", ") || `${((body || "").match(/\]\(/g) || []).length} links`,
  );
  check(
    `docs ${doc}: no report-only memory instruction`,
    Boolean(body) && !reportOnly.test(body),
  );
}

// ---------- VSIX contributions ----------
const vsixPkg = parseJson(join(root, "vscode-extension", "package.json"));
check(
  "vscode-extension: engines ^1.144.0 + vsce 4.x + id fatterdev.ibis-assistant",
  !vsixPkg.__error && vsixPkg.engines && vsixPkg.engines.vscode === "^1.144.0" &&
    /^4\./.test(String(vsixPkg.devDependencies["@vscode/vsce"])) &&
    `${vsixPkg.publisher}.${vsixPkg.name}` === "fatterdev.ibis-assistant",
  vsixPkg.__error || "ok",
);

const commandIds = (vsixPkg.contributes && vsixPkg.contributes.commands || []).map((c) => c.command);
const menuCommands = Object.values(vsixPkg.contributes && vsixPkg.contributes.menus || {})
  .flat()
  .map((m) => m.command);
check(
  "vscode-extension: every menu command is contributed",
  menuCommands.length > 0 && menuCommands.every((c) => commandIds.includes(c)),
  `${menuCommands.length} menu refs`,
);

// F4-A1: daemon attach default + Start Daemon + provider http definition.
const extensionSource = readFileSync(join(root, "vscode-extension", "extension.js"), "utf8");
const runtimeModeSetting = (((vsixPkg.contributes || {}).configuration || {}).properties || {})[
  "ibis.runtime.mode"
];
check(
  "vscode-extension: runtime.mode defaults to auto (daemon attach) with spawn/attach back-compat",
  Boolean(runtimeModeSetting) && runtimeModeSetting.default === "auto" &&
    Array.isArray(runtimeModeSetting.enum) && runtimeModeSetting.enum.includes("spawn") &&
    runtimeModeSetting.enum.includes("attach"),
  runtimeModeSetting ? `enum=${runtimeModeSetting.enum.join(",")}` : "missing setting",
);
check(
  "vscode-extension: Start Daemon command contributed + registered with ibis start probe loop",
  commandIds.includes("ibis.startDaemon") && extensionSource.includes('"ibis.startDaemon"') &&
    extensionSource.includes('"start"') && extensionSource.includes("probeReachable"),
  "feat(vscode): attach to the personal daemon by default",
);
check(
  "vscode-extension: MCP provider emits the http definition in attach/daemon mode",
  extensionSource.includes("McpHttpServerDefinition") &&
    ((vsixPkg.contributes.mcpServerDefinitionProviders || [])[0] || {}).id === "ibis",
  "provider definition { type: http, url }",
);
check(
  "vscode-extension: warnDualPluginChildren fires only in explicit spawn mode",
  extensionSource.includes('resolveBackendSelection(cfg, host).mode === "spawn"') &&
    !extensionSource.includes("configuredAttach"),
  "dual-child warning targets spawn + daemon combination",
);

// F4-A2: memory tree status filter (current default).
const memoryTreeSource = readFileSync(join(root, "vscode-extension", "memory-tree.js"), "utf8");
const statusFilterSetting = (((vsixPkg.contributes || {}).configuration || {}).properties || {})[
  "ibis.memory.statusFilter"
];
check(
  "vscode-extension: memory.statusFilter defaults to current with all in the enum",
  Boolean(statusFilterSetting) && statusFilterSetting.default === "current" &&
    Array.isArray(statusFilterSetting.enum) && statusFilterSetting.enum.includes("all") &&
    statusFilterSetting.enum.includes("current"),
  statusFilterSetting ? `enum=${statusFilterSetting.enum.join(",")}` : "missing setting",
);
check(
  "vscode-extension: Toggle Memory Status Filter contributed, in the view title, registered",
  commandIds.includes("ibis.memory.toggleStatusFilter") &&
    menuCommands.includes("ibis.memory.toggleStatusFilter") &&
    memoryTreeSource.includes('"ibis.memory.toggleStatusFilter"') &&
    memoryTreeSource.includes("memory.statusFilter"),
  "feat(vscode): memory tree status filter (current default)",
);
check(
  "vscode-extension: kind browse and search pass the status filter to the memory tools",
  memoryTreeSource.includes('"memory_list", { kind, limit: KIND_LIMIT, status }') &&
    memoryTreeSource.includes('"memory_search", { query, limit: SEARCH_LIMIT, status }') &&
    memoryTreeSource.includes('treeView.description'),
  "current -> status arg, all -> explicit all marker, view title badge",
);

// WQ-15: live activity surface + folded Memory tree.
const activityView = (vsixPkg.contributes.views.ibis || []).find(
  (v) => v.id === "ibis.activity",
);
const memoryView = (vsixPkg.contributes.views.ibis || []).find(
  (v) => v.id === "ibis.memoryExplorer",
);
check(
  "vscode-extension: Activity webview + Memory tree are the only ibis views",
  Boolean(activityView) && activityView.type === "webview" && Boolean(memoryView) &&
    !(vsixPkg.contributes.views.ibis || []).some(
      (v) => v.id === "ibis.workstreamExplorer" || v.id === "ibis.quickActions",
    ),
  `views=${(vsixPkg.contributes.views.ibis || []).map((v) => v.id).join(",")}`,
);
check(
  "vscode-extension: workstreams are folded into the Memory view (no empty second panel)",
  memoryTreeSource.includes('"memory_workstream_list", {}') &&
    memoryTreeSource.includes("workstream: ws.id || ws.name") &&
    memoryTreeSource.includes('"workstreams"') &&
    memoryTreeSource.includes('statusFilterOf'),
  "workstream root + children under the status filter",
);
check(
  "vscode-extension: memory overview caches recent/pending/kind/workstreams and hides empty roots",
  memoryTreeSource.includes("fetchRecent") &&
    memoryTreeSource.includes("entriesByKind") &&
    memoryTreeSource.includes("this.pendingCount > 0") &&
    memoryTreeSource.includes("this.recentEntries.length > 0") &&
    memoryTreeSource.includes("count.n > 0"),
  "WQ-15 overview roots",
);
check(
  "vscode-extension: empty memory store renders the welcome state, not zero buckets",
  Array.isArray(vsixPkg.contributes.viewsWelcome) &&
    vsixPkg.contributes.viewsWelcome.some(
      (w) => w.view === "ibis.memoryExplorer" && String(w.contents).includes("command:ibis.remember"),
    ),
  "viewsWelcome for ibis.memoryExplorer",
);
check(
  "vscode-extension: pending review root reads memory_review(action=list) and keeps the review actions",
  memoryTreeSource.includes('"memory_review"') &&
    memoryTreeSource.includes('"pending review"') &&
    memoryTreeSource.includes("ibisMemoryEntryPending") &&
    commandIds.includes("ibis.memory.reviewAccept") &&
    commandIds.includes("ibis.memory.reviewArchive"),
  "WQ-12 T1.5 review queue root",
);
for (const command of [
  "ibis.memory.share",
  "ibis.memory.archive",
  "ibis.memory.supersede",
  "ibis.memory.updateContent",
]) {
  const menuItem = (vsixPkg.contributes.menus["view/item/context"] || []).find(
    (m) => m.command === command,
  );
  check(
    `vscode-extension: curation command ${command} contributed, registered, and on the entry context menu`,
    commandIds.includes(command) && memoryTreeSource.includes(`"${command}"`) &&
      Boolean(menuItem) && String(menuItem.when || "").includes("ibisMemoryEntry"),
    menuItem ? `when=${menuItem.when}` : "missing menu entry",
  );
}
const correctMenu = (vsixPkg.contributes.menus["view/item/context"] || []).find(
  (m) => m.command === "ibis.memory.correct",
);
check(
  "vscode-extension: Correct Memory command contributed, registered, and on the entry context menu",
  commandIds.includes("ibis.memory.correct") &&
    extensionSource.includes('registerCommand("ibis.memory.correct"') &&
    Boolean(correctMenu) && String(correctMenu.when || "").includes("ibisMemoryEntry"),
  correctMenu ? `when=${correctMenu.when}` : "missing menu entry",
);
check(
  "vscode-extension: Update Content menu item is guarded to the owner-matching context value",
  memoryTreeSource.includes("ibisMemoryEntryUpdatable") &&
    memoryTreeSource.includes("ownedByMe"),
  "F4 §A.4 update guard",
);
check(
  "vscode-extension: git-owned claims are excluded from the curation menu with the repo-is-SoT tooltip",
  memoryTreeSource.includes("ibisMemoryEntryGit") &&
    memoryTreeSource.includes('supersede via `.ibis/claims/` commit') &&
    (vsixPkg.contributes.menus["view/item/context"] || [])
      .filter((m) => m.command === "ibis.memory.share" || m.command === "ibis.memory.archive")
      .every((m) => String(m.when).includes("(Updatable)?")),
  "store marker from memory_list (feat(server) bfa86ea) drives the context value",
);
check(
  "vscode-extension: memory tree refreshes on focus without re-running searches",
  memoryTreeSource.includes("onDidChangeTreeViewVisibility") &&
    memoryTreeSource.includes("refreshOnFocus") &&
    memoryTreeSource.includes('event.viewId === "ibis.memoryExplorer"') &&
    (memoryTreeSource.split('"memory_search"').length - 1) === 1,
  "WQ-15: search results are cached; focus refreshes the overview only",
);
const activityClientSource = readFileSync(
  join(root, "vscode-extension", "activity-client.js"),
  "utf8",
);
check(
  "vscode-extension: Activity client consumes SSE + snapshot with a polling fallback",
  activityClientSource.includes("activityUrl") &&
    activityClientSource.includes("/stream") &&
    activityClientSource.includes("text/event-stream") &&
    activityClientSource.includes("startPolling") &&
    activityClientSource.includes("startSpawnPolling"),
  "WQ-15 SSE + fallback",
);
check(
  "vscode-extension: one status bar item (activity + backend + health), no separate health item",
  extensionSource.includes("createStatusBarItem") &&
    !extensionSource.includes("createHealthStatusBar") &&
    extensionSource.includes("ibis.activity.focus") &&
    commandIds.includes("ibis.activity.refresh"),
  "WQ-15 single status bar",
);
check(
  "vscode-extension: Activity view title exposes refresh and the Memory title exposes capture",
  (vsixPkg.contributes.menus["view/title"] || []).some(
    (m) => m.command === "ibis.activity.refresh" && m.when === "view == ibis.activity",
  ) &&
    (vsixPkg.contributes.menus["view/title"] || []).some(
      (m) => m.command === "ibis.captureSession" && m.when === "view == ibis.memoryExplorer",
    ),
  "WQ-15 view/title actions",
);

// F4-A5: actor identity header + claims mode knob.
const ideHostSource = readFileSync(join(root, "ide-host", "src", "index.js"), "utf8");
const actorSetting = (((vsixPkg.contributes || {}).configuration || {}).properties || {})[
  "ibis.identity.actor"
];
const claimsSetting = (((vsixPkg.contributes || {}).configuration || {}).properties || {})[
  "ibis.claims.personalMode"
];
check(
  "vscode-extension: ibis.identity.actor setting contributed and shared by the backend resolver and the curation guard",
  Boolean(actorSetting) && actorSetting.default === "" &&
    extensionSource.includes("configuredActor") &&
    memoryTreeSource.includes("identity.actor") &&
    memoryTreeSource.includes("IBIS_ACTOR"),
  "F4 §B.4: actor resolution setting > env",
);
check(
  "vscode-extension: claims.personalMode enum stub|db_only forwarded as IBIS_CLAIMS_PERSONAL_MODE only when explicit",
  Boolean(claimsSetting) && claimsSetting.default === "stub" &&
    Array.isArray(claimsSetting.enum) && claimsSetting.enum.includes("stub") &&
    claimsSetting.enum.includes("db_only") &&
    extensionSource.includes("IBIS_CLAIMS_PERSONAL_MODE") &&
    extensionSource.includes('isExplicitlyConfigured(cfg, "claims.personalMode")'),
  "F4 §B.7: knob -> runtime env override (feat(server) 24e799e)",
);
check(
  "ide-host: attach path injects the X-Ibis-Actor header on every postJsonRpc request",
  ideHostSource.includes('"X-Ibis-Actor"') &&
    ideHostSource.includes("backend.actor") &&
    ideHostSource.includes("callMcpToolHttp(backend.url, toolName, args, backend.actor"),
  "F4 §B.4: initialize included; no header without an actor",
);
check(
  "ide-host: resolveBackend maps IBIS_ACTOR onto the http backend actor",
  ideHostSource.includes("IBIS_ACTOR") &&
    ideHostSource.includes("runHttpStdioBridge(backend.url, backend.actor"),
  "bridge http variant attributes via IBIS_ACTOR too",
);

const instructions = (vsixPkg.contributes && vsixPkg.contributes.chatInstructions) || [];
const instructionFile = instructions.length === 1
  ? join(root, "vscode-extension", instructions[0].path.replace("./", ""))
  : null;
let instructionBody = "";
try {
  instructionBody = instructionFile ? readFileSync(instructionFile, "utf8") : "";
} catch {
  /* below */
}
check(
  "vscode-extension: chatInstructions ibis-session-contract file exists with session contract",
  instructions.length === 1 && instructions[0].name === "ibis-session-contract" &&
    instructionBody.includes("load_session_context"),
  instructionBody ? `${instructionBody.length} chars` : "missing",
);
let captureSessionSource = "";
try {
  captureSessionSource = readFileSync(join(root, "vscode-extension", "capture-session.js"), "utf8");
} catch {
  /* below */
}
check(
  "vscode-extension: Capture Session command contributed + registered + reachable from the Memory title",
  commandIds.includes("ibis.captureSession") &&
    extensionSource.includes('registerCommand("ibis.captureSession"') &&
    (vsixPkg.contributes.menus["view/title"] || []).some(
      (m) => m.command === "ibis.captureSession" && m.when === "view == ibis.memoryExplorer",
    ),
  "Ibis Assistant: Capture Session",
);
check(
  "vscode-extension: Capture Session uses git state + capture_session_delta",
  captureSessionSource.includes("capture_session_delta") &&
    captureSessionSource.includes("status") &&
    captureSessionSource.includes("diff") &&
    captureSessionSource.includes("MAX_CAPTURE_CHARS"),
  captureSessionSource ? "git status/diff + bounded digest" : "missing",
);
check(
  "vscode-extension: session contract documents agent-driven end-of-turn capture",
  instructionBody.includes("End-of-turn capture") &&
    instructionBody.includes("capture_session_delta") &&
    instructionBody.includes("capture_observation"),
  "explicit command + agent instruction",
);

const walkthroughSteps = (((vsixPkg.contributes || {}).walkthroughs || [])[0] || {}).steps || [];
check(
  "vscode-extension: onboarding walkthrough has 4 steps",
  walkthroughSteps.length === 4,
  walkthroughSteps.map((s) => s.id).join(","),
);

// ---------- distribution manifests ----------
const serverJson = parseJson(join(root, "server.json"));
check(
  "server.json: io.github.fatterdev/ibis on the current registry schema",
  !serverJson.__error &&
    serverJson.name === "io.github.fatterdev/ibis" &&
    typeof serverJson.version === "string" &&
    serverJson.version.length > 0 &&
    typeof serverJson.description === "string" &&
    serverJson.description.length <= 100 &&
    typeof serverJson.$schema === "string" &&
    serverJson.$schema.includes("2025-12-11") &&
    serverJson.repository &&
    serverJson.repository.url === "https://github.com/fatterdev/ibis-assistant" &&
    typeof serverJson.websiteUrl === "string" &&
    serverJson.websiteUrl.startsWith("https://"),
  serverJson.__error || `v${serverJson.version}`,
);

const marketplaceJson = parseJson(join(root, "marketplace", "marketplace.json"));
const ibisPluginEntry = (marketplaceJson.plugins || [])[0] || {};
check(
  "marketplace.json: ibis plugin listed (github source, path plugin/)",
  !marketplaceJson.__error && ibisPluginEntry.name === "ibis" &&
    ibisPluginEntry.source && ibisPluginEntry.source.repo === "fatterdev/ibis-assistant" &&
    ibisPluginEntry.source.path === "plugin",
  marketplaceJson.__error || "ok",
);

// ---------- badges / deep links ----------
const vsixReadme = readFileSync(join(root, "vscode-extension", "README.md"), "utf8");
check(
  "vsix README: vscode:mcp/install badge present",
  vsixReadme.includes("vscode:mcp/install?%7B%22name%22%3A%22ibis%22"),
);
const marketplaceReadme = readFileSync(join(root, "marketplace", "README.md"), "utf8");
check(
  "marketplace README: vscode://chat-plugin/install deep link present",
  marketplaceReadme.includes("vscode://chat-plugin/install?source=fatterdev/ibis-marketplace&plugin=ibis"),
);

// ---------- summary ----------
console.log("");
console.log(`R3/R4 Parte A smoke: ${pass} PASS, ${fail} FAIL`);
process.exit(fail === 0 ? 0 : 1);