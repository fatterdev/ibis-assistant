// Refreshes the committed screenshots in site/assets/shots/.
//
// The Activity, Operations and Runtime images are rendered from the real
// webview bundle (vscode-extension/media/activity.css + activity.js) in Chrome
// through Playwright. The state is curated sample data; the UI code is the
// product code. The Settings images are captured from a running daemon at
// http://127.0.0.1:3030/settings/ (override with IBIS_SETTINGS_URL); without a
// daemon they are skipped with a warning.
//
// Run from site/: npm run shots
import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { chromium } from "playwright-core";

const siteRoot = process.cwd();
if (!fs.existsSync(path.join(siteRoot, "astro.config.mjs"))) {
  console.error("build-screenshots: run from site/ (npm run shots)");
  process.exit(1);
}
const repoRoot = path.resolve(siteRoot, "..");
const shotsRoot = path.join(siteRoot, "assets", "shots");
const cacheRoot = path.join(siteRoot, ".cache", "shot-harness");
fs.mkdirSync(shotsRoot, { recursive: true });
fs.mkdirSync(cacheRoot, { recursive: true });

const now = new Date().toISOString();
const topology = {
  generated_at: now,
  server: {
    role: "standalone",
    version: "0.3.0",
    uptime_secs: 3720,
    mode: "standalone",
    port: 3030,
    duties: ["primary"],
    leases: 1,
    peers: 2,
  },
  clients: [
    {
      id: "sess_aaaaaaaaaaaa",
      name: "Visual Studio Code",
      version: "1.151",
      protocol: "streamable_http",
      transport: "streamable_http",
      actor: "agent:copilot",
      connected_at: new Date(Date.now() - 600000).toISOString(),
      last_seen: new Date(Date.now() - 5000).toISOString(),
      tool_calls: 12,
      errors: 0,
      last_tool: "memory_add",
      status: "connected",
    },
    {
      id: "sess_bbbbbbbbbbbb",
      name: "Cursor",
      version: "0.9",
      protocol: "stdio",
      transport: "stdio",
      actor: "agent:cursor",
      connected_at: new Date(Date.now() - 900000).toISOString(),
      last_seen: new Date(Date.now() - 120000).toISOString(),
      tool_calls: 8,
      errors: 0,
      last_tool: "why_changed",
      status: "connected",
    },
  ],
  database: {
    mode: "embedded",
    connected: true,
    sidecar: true,
    latency_ms: 0.8,
    size_bytes: 1024 * 1024,
    journal_bytes: 4096,
    tables: [{ table: "memory", rows: 42 }],
  },
  ai: {
    reasoning: { provider: "together", model: "deepseek", functional: true },
    embedding: { provider: "ollama", model: "nomic", functional: true },
    calls: 12,
    errors: 0,
    tokens: 1200,
    latency_p95_ms: 120.5,
    providers: [
      {
        id: "together/deepseek",
        calls: 12,
        errors: 0,
        tokens: 1200,
        latency_p95_ms: 120.5,
      },
    ],
    endpoints: [{ name: "together", kind: "openai_chat", host: "api.together.xyz" }],
  },
  health: { status: "ok", warnings: [], advice: [] },
};

const events = [
  {
    seq: 1,
    id: "act_1",
    ts: now,
    kind: "tool",
    status: "running",
    tool: "analyze_logs",
    actor: "agent:copilot",
    client_id: "sess_aaaaaaaaaaaa",
    client_name: "Visual Studio Code",
    project: "ibis-assistant",
    title: "analyze_logs · ibis-assistant",
    message: "parsing 1.2k lines",
    progress: { done: 620, total: 1000, message: "parsing 1.2k lines" },
    refs: {},
  },
  {
    seq: 2,
    id: "act_2",
    ts: now,
    kind: "tool",
    status: "queued",
    tool: "ingest_code",
    actor: "agent:copilot",
    client_id: "sess_aaaaaaaaaaaa",
    client_name: "Visual Studio Code",
    project: "ibis-assistant",
    title: "ingest_code · ibis-assistant",
    message: "queued behind log analysis",
    refs: {},
  },
  {
    seq: 3,
    id: "act_3",
    ts: now,
    kind: "memory",
    status: "ok",
    tool: "memory_add",
    actor: "agent:cursor",
    client_id: "sess_bbbbbbbbbbbb",
    client_name: "Cursor",
    project: "ibis-assistant",
    title: "decision · Vendor ide-host",
    refs: { memory_id: "memory:mem_1" },
  },
  {
    seq: 4,
    id: "act_4",
    ts: now,
    kind: "memory",
    status: "ok",
    tool: "capture_session_delta",
    actor: "agent:copilot",
    client_id: "sess_aaaaaaaaaaaa",
    client_name: "Visual Studio Code",
    project: "ibis-assistant",
    title: "Session captured · 4 memories distilled",
    refs: { memory_id: "memory:mem_2" },
  },
];

const baseState = {
  mode: "sse",
  connected: true,
  lastError: "",
  events,
  summary: { running: 1, queued: 1, failed: 0, total: 4 },
  pending: [
    { id: "mem_3", title: "Review the log source path", kind: "decision", updated_at: now },
    { id: "mem_4", title: "SurrealDB 4.0.0 is pinned", kind: "constraint", updated_at: now },
  ],
  logSources: [
    { id: "src_1", path: "C:\\logs\\gateway.log", lines: 1280, status: "watching" },
  ],
  health: { status: "ok", warnings: [] },
  workspaceName: "ibis-assistant",
  actor: "fabio",
  defaultKind: "fact",
  topology,
  workspace: {
    repos: [
      { name: "ibis-assistant", in_ibis: true, memories: 42, files: 719 },
      { name: "rpt-studio", in_ibis: false, memories: 0 },
    ],
    error: "",
    loading: false,
    needed: true,
    configured: true,
  },
  usage: [
    { title: "Session contract", description: "Load context once." },
    { title: "Tool map", description: "why_changed · memory_search." },
  ],
  operations: {
    dismissed: [],
    hiddenStale: false,
    filter: { actor: "", client: "" },
  },
};

const theme = {
  "--vscode-font-family": "'Segoe UI', system-ui, sans-serif",
  "--vscode-font-size": "13px",
  "--vscode-foreground": "#cccccc",
  "--vscode-descriptionForeground": "#9d9d9d",
  "--vscode-editor-background": "#1e1e1e",
  "--vscode-sideBar-background": "#252526",
  "--vscode-panel-border": "#3c3c3c",
  "--vscode-button-background": "#0e639c",
  "--vscode-button-foreground": "#ffffff",
  "--vscode-button-hoverBackground": "#1177bb",
  "--vscode-button-secondaryBackground": "#3a3d41",
  "--vscode-button-secondaryForeground": "#cccccc",
  "--vscode-button-secondaryHoverBackground": "#45494e",
  "--vscode-button-border": "#3c3c3c",
  "--vscode-menu-background": "#252526",
  "--vscode-menu-border": "#454545",
  "--vscode-menu-selectionBackground": "#094771",
  "--vscode-menu-selectionForeground": "#ffffff",
  "--vscode-list-hoverBackground": "#2a2d2e",
  "--vscode-list-activeSelectionBackground": "#094771",
  "--vscode-list-activeSelectionForeground": "#ffffff",
  "--vscode-list-inactiveSelectionBackground": "#37373d",
  "--vscode-input-background": "#3c3c3c",
  "--vscode-input-foreground": "#cccccc",
  "--vscode-input-border": "#3c3c3c",
  "--vscode-focusBorder": "#007fd4",
  "--vscode-badge-background": "#4d4d4d",
  "--vscode-badge-foreground": "#ffffff",
  "--vscode-testing-iconPassed": "#3fb950",
  "--vscode-testing-iconFailed": "#f85149",
  "--vscode-charts-yellow": "#cca700",
  "--vscode-charts-green": "#89d185",
  "--vscode-charts-blue": "#3794ff",
  "--vscode-charts-red": "#f14c4c",
  "--vscode-charts-orange": "#d18616",
  "--vscode-progressBar-background": "#0e70c0",
  "--vscode-editorWidget-background": "#252526",
  "--vscode-widget-shadow": "rgba(0,0,0,0.36)",
  "--vscode-panel-background": "#1e1e1e",
  "--vscode-textLink-foreground": "#3794ff",
  "--vscode-textCodeBlock-background": "#2d2d2d",
  "--vscode-editor-font-family": "'Cascadia Code', ui-monospace, monospace",
};

function harness(view, width, height) {
  const state = { ...baseState, view };
  const cssVars = Object.entries(theme)
    .map(([key, value]) => `  ${key}: ${value};`)
    .join("\n");
  return `<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8" />
<style>
:root {
${cssVars}
  color-scheme: dark;
}
html, body { background: #1e1e1e; }
body { width: ${width}px; min-height: ${height}px; box-sizing: border-box; }
</style>
<link rel="stylesheet" href="${pathToFileURL(path.join(repoRoot, "vscode-extension", "media", "activity.css")).href}" />
</head>
<body>
<div id="app" aria-live="polite"><div class="empty">Loading Ibis activity.</div></div>
<div id="capture"></div>
<div id="search"></div>
<script>
  window.acquireVsCodeApi = () => ({ postMessage: () => {}, getState: () => undefined, setState: () => {} });
  window.__state = ${JSON.stringify(state)};
</script>
<script src="${pathToFileURL(path.join(repoRoot, "vscode-extension", "media", "activity.js")).href}"></script>
<script>
  window.postMessage({ type: "state", state: window.__state }, "*");
</script>
</body>
</html>`;
}

async function captureWebviews(browser) {
  const shots = [
    { view: "sidebar", width: 380, height: 640, name: "activity-sidebar.png" },
    { view: "operations", width: 1280, height: 420, name: "operations.png" },
    { view: "runtime", width: 960, height: 560, name: "runtime.png" },
  ];
  for (const shot of shots) {
    const file = path.join(cacheRoot, `${shot.view}.html`);
    fs.writeFileSync(file, harness(shot.view, shot.width, shot.height));
    const page = await browser.newPage({
      viewport: { width: shot.width, height: shot.height },
      deviceScaleFactor: 2,
    });
    await page.goto(pathToFileURL(file).href, { waitUntil: "load" });
    await page.waitForTimeout(800);
    if (shot.view === "operations") {
      const row = page.locator(".ops-row").first();
      if (await row.count()) {
        await row.click();
        await page.waitForTimeout(300);
      }
    }
    await page.screenshot({ path: path.join(shotsRoot, shot.name), fullPage: true });
    await page.close();
    console.log(`  ${shot.name}`);
  }
}

async function captureSettings(browser) {
  const url = process.env.IBIS_SETTINGS_URL ?? "http://127.0.0.1:3030/settings/";
  try {
    const response = await fetch(url, { signal: AbortSignal.timeout(3000) });
    if (!response.ok) throw new Error(`HTTP ${response.status}`);
  } catch (error) {
    console.warn(`  settings skipped: ${url} is not reachable (${error.message})`);
    return;
  }

  const page = await browser.newPage({
    viewport: { width: 1440, height: 1000 },
    deviceScaleFactor: 2,
  });
  await page.goto(url, { waitUntil: "networkidle", timeout: 30000 });
  await page.waitForTimeout(1200);

  const tabs = [
    { screen: "overview", name: "settings-overview.png", height: 720 },
    { screen: "onboarding-flow", name: "settings-onboarding.png", height: 1000 },
  ];
  for (const tab of tabs) {
    const button = page.locator(`button[data-screen="${tab.screen}"]`);
    if (await button.count()) {
      await button.click();
      await page.waitForTimeout(800);
    }
    await page.setViewportSize({ width: 1440, height: tab.height });
    await page.screenshot({ path: path.join(shotsRoot, tab.name), fullPage: false });
    console.log(`  ${tab.name}`);
  }
  await page.close();
}

const browser = await chromium.launch({ channel: "chrome", headless: true });
try {
  console.log("build-screenshots: webviews");
  await captureWebviews(browser);
  console.log("build-screenshots: settings");
  await captureSettings(browser);
} finally {
  await browser.close();
}
console.log(`build-screenshots: done -> ${path.relative(siteRoot, shotsRoot)}`);
