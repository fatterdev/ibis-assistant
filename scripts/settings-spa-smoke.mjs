#!/usr/bin/env node
// Headless Chrome smoke for the embedded settings SPA (WQ-8 R8).
//
// The harness expects a running settings server (see
// `crates/ibis-settings/tests/spa_browser_smoke.rs`) and drives the real page
// through the Chrome DevTools Protocol. No npm dependencies: Node >= 22 ships
// a global WebSocket and fetch.
//
// Usage:
//   node scripts/settings-spa-smoke.mjs --url http://127.0.0.1:<port>/settings/
//
// Options:
//   --url <url>             Settings SPA URL (or IBIS_SETTINGS_SPA_URL)
//   --chrome <path>         Chrome/Chromium binary (or CHROME_PATH)
//   --artifacts-dir <dir>   Where result.json/dom.html/screenshot.png go
//                           (default: artifacts/settings-spa-smoke)
//   --timeout-ms <ms>       Per-wait budget (default: 30000)
//
// Exit code 0 = all assertions passed and no console errors were observed.

import { spawn } from "node:child_process";
import { existsSync } from "node:fs";
import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";

const REQUIRED_SCREENS = [
  { screen: "onboarding-flow", label: "Onboarding", heading: "onboarding" },
  { screen: "providers", label: "Providers", heading: "providers" },
  { screen: "agents", label: "Agents", heading: "agents" },
  { screen: "embeddings", label: "Embeddings", heading: "embeddings" },
  { screen: "defaults", label: "Defaults", heading: "defaults" },
  { screen: "migration", label: "Migration", heading: "migration" },
  { screen: "diagnostics", label: "Diagnostics", heading: "diagnostics" },
  { screen: "approvals", label: "Approvals", heading: "approvals" },
];

const ONBOARDING_PRESETS = [
  "local-first",
  "free-first",
  "subscription-first",
  "byok",
  "custom",
];

function usage() {
  return `Usage: node scripts/settings-spa-smoke.mjs --url <settings-url> [--chrome <path>]

Environment fallbacks: IBIS_SETTINGS_SPA_URL, CHROME_PATH.
See scripts/settings-spa-smoke.md for the full local and CI procedure.`;
}

function parseArgs(argv) {
  const options = {
    url: process.env.IBIS_SETTINGS_SPA_URL || "",
    chrome: process.env.CHROME_PATH || "",
    artifactsDir: "artifacts/settings-spa-smoke",
    timeoutMs: 30000,
    help: false,
  };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    switch (arg) {
      case "--url":
        options.url = argv[++i] || "";
        break;
      case "--chrome":
        options.chrome = argv[++i] || "";
        break;
      case "--artifacts-dir":
        options.artifactsDir = argv[++i] || options.artifactsDir;
        break;
      case "--timeout-ms":
        options.timeoutMs = Number(argv[++i] || options.timeoutMs);
        break;
      case "--help":
      case "-h":
        options.help = true;
        break;
      default:
        throw new Error(`unknown argument: ${arg}`);
    }
  }
  return options;
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function chromeCandidates() {
  if (process.platform === "win32") {
    const roots = [
      process.env.PROGRAMFILES,
      process.env["PROGRAMFILES(X86)"],
      process.env.LOCALAPPDATA,
    ].filter(Boolean);
    return roots.map((root) =>
      path.join(root, "Google", "Chrome", "Application", "chrome.exe"),
    );
  }
  if (process.platform === "darwin") {
    return [
      "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
      "/Applications/Chromium.app/Contents/MacOS/Chromium",
    ];
  }
  return [
    "/usr/bin/google-chrome",
    "/usr/bin/google-chrome-stable",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
    "/snap/bin/chromium",
  ];
}

function findChrome(explicit) {
  if (explicit) {
    if (!existsSync(explicit)) {
      throw new Error(`Chrome binary not found: ${explicit}`);
    }
    return explicit;
  }
  for (const candidate of chromeCandidates()) {
    if (candidate && existsSync(candidate)) {
      return candidate;
    }
  }
  throw new Error(
    "Chrome/Chromium not found. Pass --chrome <path> or set CHROME_PATH.",
  );
}

class CdpClient {
  constructor(ws) {
    this.ws = ws;
    this.nextId = 0;
    this.pending = new Map();
    this.handlers = new Map();
    this.closed = false;
    ws.addEventListener("message", (event) => {
      let message;
      try {
        message = JSON.parse(String(event.data));
      } catch {
        return;
      }
      if (message.id !== undefined) {
        const pending = this.pending.get(message.id);
        if (!pending) return;
        this.pending.delete(message.id);
        clearTimeout(pending.timer);
        if (message.error) {
          pending.reject(
            new Error(
              `${pending.method}: ${message.error.message || "CDP error"}`,
            ),
          );
        } else {
          pending.resolve(message.result || {});
        }
        return;
      }
      if (!message.method) return;
      const handlers = this.handlers.get(message.method) || [];
      for (const handler of handlers) {
        try {
          handler(message.params || {});
        } catch (error) {
          // A listener must never break the protocol loop.
          console.error(`listener error for ${message.method}:`, error);
        }
      }
    });
    ws.addEventListener("close", () => {
      this.closed = true;
      for (const pending of this.pending.values()) {
        clearTimeout(pending.timer);
        pending.reject(new Error(`CDP connection closed during ${pending.method}`));
      }
      this.pending.clear();
    });
  }

  static connect(url, timeoutMs = 10000) {
    return new Promise((resolve, reject) => {
      const ws = new WebSocket(url);
      const timer = setTimeout(() => {
        try {
          ws.close();
        } catch {
          // ignore
        }
        reject(new Error(`timed out connecting to ${url}`));
      }, timeoutMs);
      ws.addEventListener(
        "open",
        () => {
          clearTimeout(timer);
          resolve(new CdpClient(ws));
        },
        { once: true },
      );
      ws.addEventListener(
        "error",
        () => {
          clearTimeout(timer);
          reject(new Error(`WebSocket error connecting to ${url}`));
        },
        { once: true },
      );
    });
  }

  on(method, handler) {
    const handlers = this.handlers.get(method) || [];
    handlers.push(handler);
    this.handlers.set(method, handlers);
  }

  send(method, params = {}, timeoutMs = 30000) {
    if (this.closed) {
      return Promise.reject(new Error(`CDP connection is closed (${method})`));
    }
    const id = (this.nextId += 1);
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`CDP timeout after ${timeoutMs}ms: ${method}`));
      }, timeoutMs);
      timer.unref?.();
      this.pending.set(id, { resolve, reject, method, timer });
      this.ws.send(JSON.stringify({ id, method, params }));
    });
  }

  close() {
    try {
      this.ws.close();
    } catch {
      // ignore
    }
  }
}

async function launchChrome(chromePath, timeoutMs) {
  const userDataDir = await fs.mkdtemp(path.join(os.tmpdir(), "ibis-spa-smoke-"));
  const args = [
    "--headless=new",
    "--remote-debugging-port=0",
    `--user-data-dir=${userDataDir}`,
    "--no-first-run",
    "--no-default-browser-check",
    "--disable-background-networking",
    "--disable-component-update",
    "--disable-default-apps",
    "--disable-extensions",
    "--disable-sync",
    "--disable-features=Translate,MediaRouter,OptimizationHints",
    "--metrics-recording-only",
    "--mute-audio",
    "--hide-scrollbars",
    "--window-size=1280,1600",
    "about:blank",
  ];
  if (process.platform === "linux") {
    args.unshift("--no-sandbox", "--disable-dev-shm-usage");
  }

  const child = spawn(chromePath, args, {
    stdio: ["ignore", "ignore", "pipe"],
    windowsHide: true,
  });
  let stderr = "";
  child.stderr.on("data", (chunk) => {
    stderr = (stderr + chunk.toString()).slice(-8000);
  });
  child.on("error", (error) => {
    stderr += `\nspawn error: ${error.message}`;
  });

  const portFile = path.join(userDataDir, "DevToolsActivePort");
  let port = 0;
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (child.exitCode !== null) {
      throw new Error(
        `Chrome exited before the DevTools port was ready (code ${child.exitCode}).\n${stderr}`,
      );
    }
    if (existsSync(portFile)) {
      const content = await fs.readFile(portFile, "utf8");
      port = Number(content.split(/\r?\n/)[0]);
      if (port > 0) break;
    }
    await sleep(100);
  }
  if (!port) {
    child.kill();
    throw new Error(`timed out waiting for Chrome DevToolsActivePort.\n${stderr}`);
  }

  const base = `http://127.0.0.1:${port}`;
  let version = {};
  for (let i = 0; i < 100; i += 1) {
    try {
      const response = await fetch(`${base}/json/version`, {
        signal: AbortSignal.timeout(2000),
      });
      if (response.ok) {
        version = await response.json();
        break;
      }
    } catch {
      // Chrome is still starting.
    }
    await sleep(100);
  }

  let targets = [];
  try {
    const response = await fetch(`${base}/json/list`, {
      signal: AbortSignal.timeout(2000),
    });
    if (response.ok) targets = await response.json();
  } catch {
    // fall through to /json/new
  }
  let page = targets.find((target) => target.type === "page");
  if (!page) {
    const response = await fetch(`${base}/json/new?about:blank`, {
      method: "PUT",
      signal: AbortSignal.timeout(2000),
    });
    if (!response.ok) {
      child.kill();
      throw new Error(`could not create a Chrome page target (${response.status})`);
    }
    page = await response.json();
  }
  if (!page.webSocketDebuggerUrl) {
    child.kill();
    throw new Error("Chrome page target has no webSocketDebuggerUrl");
  }

  return {
    child,
    userDataDir,
    port,
    version,
    wsUrl: page.webSocketDebuggerUrl,
    stderr: () => stderr,
  };
}

async function evaluate(cdp, expression) {
  const response = await cdp.send("Runtime.evaluate", {
    expression,
    returnByValue: true,
    awaitPromise: true,
    userGesture: true,
  });
  if (response.exceptionDetails) {
    const detail =
      response.exceptionDetails.exception?.description ||
      response.exceptionDetails.text ||
      "unknown page exception";
    throw new Error(`page evaluation failed: ${detail}`);
  }
  return response.result?.value;
}

async function waitForCondition(cdp, expression, timeoutMs, description) {
  const deadline = Date.now() + timeoutMs;
  let last;
  while (Date.now() < deadline) {
    last = await evaluate(cdp, expression);
    if (last) return last;
    await sleep(100);
  }
  throw new Error(`timed out waiting for ${description} (last value: ${JSON.stringify(last)})`);
}

async function main() {
  if (typeof WebSocket === "undefined") {
    throw new Error("Node >= 22 is required: the global WebSocket is missing");
  }
  const options = parseArgs(process.argv.slice(2));
  if (options.help) {
    console.log(usage());
    return 0;
  }
  if (!options.url) {
    console.error(usage());
    return 2;
  }
  if (!Number.isFinite(options.timeoutMs) || options.timeoutMs <= 0) {
    throw new Error("--timeout-ms must be a positive number");
  }

  const chromePath = findChrome(options.chrome);
  const artifactsDir = path.resolve(options.artifactsDir);
  await fs.mkdir(artifactsDir, { recursive: true });

  const result = {
    ok: false,
    url: options.url,
    chrome: chromePath,
    browser: null,
    startedAt: new Date().toISOString(),
    snapshot: null,
    console: {
      uncaughtExceptions: [],
      consoleErrors: [],
      logErrors: [],
      warnings: [],
    },
    failures: [],
    error: null,
  };

  let chrome = null;
  let cdp = null;
  try {
    chrome = await launchChrome(chromePath, options.timeoutMs);
    result.browser = chrome.version.Browser || null;
    cdp = await CdpClient.connect(chrome.wsUrl, options.timeoutMs);

    cdp.on("Runtime.exceptionThrown", (params) => {
      const details = params.exceptionDetails || {};
      result.console.uncaughtExceptions.push({
        text: details.text || "",
        description: details.exception?.description || "",
        url: details.url || "",
        lineNumber: details.lineNumber,
      });
    });
    cdp.on("Runtime.consoleAPICalled", (params) => {
      const type = params.type || "log";
      const text = (params.args || [])
        .map((arg) => {
          if (arg.value !== undefined) return String(arg.value);
          return arg.description || arg.type || "";
        })
        .join(" ");
      if (type === "error" || type === "assert") {
        result.console.consoleErrors.push({ type, text });
      } else if (type === "warning") {
        result.console.warnings.push(text);
      }
    });
    cdp.on("Log.entryAdded", (params) => {
      const entry = params.entry || {};
      if (entry.level !== "error") return;
      // The server answers /favicon.ico with 204; filter anyway so an
      // unrelated browser quirk cannot hide the real signal.
      if (entry.url && entry.url.endsWith("/favicon.ico")) return;
      result.console.logErrors.push({
        source: entry.source || "",
        text: entry.text || "",
        url: entry.url || "",
      });
    });

    await cdp.send("Page.enable");
    await cdp.send("Runtime.enable");
    await cdp.send("Log.enable");

    const navigation = await cdp.send("Page.navigate", { url: options.url });
    if (navigation.errorText) {
      throw new Error(`navigation failed: ${navigation.errorText}`);
    }

    await waitForCondition(
      cdp,
      `(() => {
        const probe = document.getElementById("probe");
        return document.readyState === "complete" &&
          typeof state !== "undefined" && !!state.data &&
          !!probe && probe.textContent.trim() !== "Loading…";
      })()`,
      options.timeoutMs,
      "the settings SPA to load /api/v1/settings",
    );

    const snapshot = await evaluate(
      cdp,
      `(() => {
        const tabs = [...document.querySelectorAll(".tab")].map((tab) => ({
          screen: tab.dataset.screen || "",
          label: (tab.textContent || "").trim(),
        }));
        const screenIds = [
          "overview",
          "onboarding-flow",
          "providers",
          "agents",
          "embeddings",
          "defaults",
          "migration",
          "diagnostics",
          "approvals",
          "memory-section",
        ];
        const screens = {};
        for (const id of screenIds) {
          const section = document.getElementById(id);
          screens[id] = section
            ? {
                heading: (section.querySelector("h2")?.textContent || "").trim(),
                active: section.classList.contains("active"),
              }
            : null;
        }
        const banner = document.getElementById("onboarding");
        const presets = [...document.querySelectorAll("#onboarding-flow [data-onboarding-preset]")]
          .map((button) => button.dataset.onboardingPreset || "");
        return {
          title: document.title,
          tabs,
          screens,
          banner: banner
            ? {
                hidden: banner.hidden,
                text: (document.getElementById("onboarding-text")?.textContent || "").trim(),
              }
            : null,
          onboarding: {
            steps: document.querySelectorAll("#onboarding-flow .onboarding-step").length,
            presets,
            agentOptions: document.querySelectorAll("#onboarding-agent option").length,
            embeddingModes: document.querySelectorAll("#onboarding-embedding-mode option").length,
            applyButton: !!document.getElementById("onboarding-apply"),
            openButton: !!document.getElementById("onboarding-open"),
          },
          overviewCards: document.querySelectorAll("#overview-summary .summary-card").length,
          agentCards: document.querySelectorAll("#agent-list > *").length,
          stylesheets: document.styleSheets.length,
          styleRules: (() => {
            try {
              return document.styleSheets[0]?.cssRules.length || 0;
            } catch {
              return 0;
            }
          })(),
          probe: (document.getElementById("probe")?.textContent || "").trim(),
          stateLoaded: typeof state !== "undefined" && !!state.data,
        };
      })()`,
    );
    result.snapshot = snapshot;

    const failures = result.failures;
    const fail = (message) => failures.push(message);

    if (snapshot.title !== "Ibis Assistant Settings") {
      fail(`unexpected document title: ${JSON.stringify(snapshot.title)}`);
    }
    if (!snapshot.stateLoaded) {
      fail("the SPA state did not load from /api/v1/settings");
    }
    if (!snapshot.probe || snapshot.probe === "Loading…") {
      fail(`overview probe did not render: ${JSON.stringify(snapshot.probe)}`);
    }
    if (snapshot.stylesheets < 1 || snapshot.styleRules < 1) {
      fail(
        `style.css did not load (stylesheets=${snapshot.stylesheets}, rules=${snapshot.styleRules})`,
      );
    }
    if (snapshot.overviewCards < 5) {
      fail(`overview summary rendered ${snapshot.overviewCards} cards, expected >= 5`);
    }
    if (snapshot.agentCards < 1) {
      fail("the Agents screen rendered no agent cards");
    }

    const tabsByScreen = new Map(snapshot.tabs.map((tab) => [tab.screen, tab]));
    for (const required of REQUIRED_SCREENS) {
      const tab = tabsByScreen.get(required.screen);
      if (!tab) {
        fail(`missing tab for screen "${required.screen}"`);
      } else if (tab.label.toLowerCase() !== required.label.toLowerCase()) {
        fail(
          `tab "${required.screen}" has label ${JSON.stringify(tab.label)}, expected ${JSON.stringify(required.label)}`,
        );
      }
      const screen = snapshot.screens[required.screen];
      if (!screen) {
        fail(`missing section #${required.screen}`);
      } else if (!screen.heading.toLowerCase().includes(required.heading.toLowerCase())) {
        fail(
          `section #${required.screen} heading ${JSON.stringify(screen.heading)} does not mention "${required.heading}"`,
        );
      }
    }

    if (!snapshot.banner) {
      fail("missing the first-run banner #onboarding");
    } else {
      if (snapshot.banner.hidden) {
        fail("the first-run banner is hidden on a config with no providers/agents");
      }
      if (snapshot.banner.text.length < 20) {
        fail(`the first-run banner text is empty: ${JSON.stringify(snapshot.banner.text)}`);
      }
    }
    if (!snapshot.onboarding.openButton) {
      fail("missing the #onboarding-open action");
    }
    if (snapshot.onboarding.steps < 5) {
      fail(`onboarding rendered ${snapshot.onboarding.steps} steps, expected >= 5`);
    }
    for (const preset of ONBOARDING_PRESETS) {
      if (!snapshot.onboarding.presets.includes(preset)) {
        fail(`onboarding preset "${preset}" is missing`);
      }
    }
    if (snapshot.onboarding.agentOptions < 1) {
      fail("the onboarding agent picker has no options");
    }
    if (snapshot.onboarding.embeddingModes !== 3) {
      fail(
        `the onboarding embedding picker has ${snapshot.onboarding.embeddingModes} options, expected 3`,
      );
    }
    if (!snapshot.onboarding.applyButton) {
      fail("missing the #onboarding-apply action");
    }

    // Click every required tab and confirm the matching screen becomes active.
    for (const required of REQUIRED_SCREENS) {
      const clicked = await evaluate(
        cdp,
        `(() => {
          const tab = document.querySelector('.tab[data-screen="${required.screen}"]');
          if (!tab) return false;
          tab.click();
          return true;
        })()`,
      );
      if (!clicked) {
        fail(`could not click the "${required.screen}" tab`);
        continue;
      }
      await sleep(60);
      const active = await evaluate(
        cdp,
        `document.querySelector(".screen.active")?.id || ""`,
      );
      if (active !== required.screen) {
        fail(`clicking "${required.screen}" activated ${JSON.stringify(active)}`);
      }
    }

    // The banner action must land on the onboarding screen too.
    await evaluate(cdp, `document.querySelector('.tab[data-screen="overview"]')?.click()`);
    await sleep(30);
    const opened = await evaluate(
      cdp,
      `(() => {
        const button = document.getElementById("onboarding-open");
        if (!button) return false;
        button.click();
        return true;
      })()`,
    );
    if (!opened) {
      fail("could not click #onboarding-open");
    } else {
      await sleep(60);
      const active = await evaluate(
        cdp,
        `document.querySelector(".screen.active")?.id || ""`,
      );
      if (active !== "onboarding-flow") {
        fail(`#onboarding-open activated ${JSON.stringify(active)}, expected "onboarding-flow"`);
      }
    }

    // Let async renders and the approvals poller settle before reading the
    // console buffer.
    await sleep(500);

    if (result.console.uncaughtExceptions.length > 0) {
      fail(`${result.console.uncaughtExceptions.length} uncaught page exception(s)`);
    }
    if (result.console.consoleErrors.length > 0) {
      fail(`${result.console.consoleErrors.length} console.error call(s)`);
    }
    if (result.console.logErrors.length > 0) {
      fail(`${result.console.logErrors.length} browser log error(s)`);
    }

    const dom = await evaluate(cdp, "document.documentElement.outerHTML");
    await fs.writeFile(path.join(artifactsDir, "dom.html"), dom, "utf8");
    try {
      const screenshot = await cdp.send("Page.captureScreenshot", {
        format: "png",
        fromSurface: true,
        captureBeyondViewport: true,
      });
      await fs.writeFile(
        path.join(artifactsDir, "screenshot.png"),
        Buffer.from(screenshot.data, "base64"),
      );
    } catch (error) {
      result.console.warnings.push(`screenshot failed: ${error.message}`);
    }

    result.ok = failures.length === 0;
  } catch (error) {
    result.error = error.stack || String(error);
    result.failures.push(`harness error: ${error.message || error}`);
  } finally {
    if (cdp) cdp.close();
    if (chrome) {
      chrome.child.kill();
      try {
        await fs.rm(chrome.userDataDir, { recursive: true, force: true });
      } catch {
        // Chrome may still hold files on Windows; the OS temp cleaner wins.
      }
      if (!result.ok && chrome.stderr()) {
        result.console.warnings.push(`chrome stderr: ${chrome.stderr()}`);
      }
    }
    result.finishedAt = new Date().toISOString();
    const consoleLines = [
      `uncaughtExceptions: ${JSON.stringify(result.console.uncaughtExceptions, null, 2)}`,
      `consoleErrors: ${JSON.stringify(result.console.consoleErrors, null, 2)}`,
      `logErrors: ${JSON.stringify(result.console.logErrors, null, 2)}`,
      `warnings: ${JSON.stringify(result.console.warnings, null, 2)}`,
    ].join("\n");
    await fs.writeFile(path.join(artifactsDir, "console.txt"), `${consoleLines}\n`, "utf8");
    await fs.writeFile(
      path.join(artifactsDir, "result.json"),
      `${JSON.stringify(result, null, 2)}\n`,
      "utf8",
    );
  }

  console.log(JSON.stringify(result, null, 2));
  if (result.ok) {
    console.log(`SPA_SMOKE_OK ${options.url}`);
    return 0;
  }
  console.error(`SPA_SMOKE_FAILED ${result.failures.length} failure(s)`);
  return 1;
}

main()
  .then((code) => {
    process.exitCode = code;
  })
  .catch((error) => {
    console.error(error.stack || String(error));
    process.exitCode = 1;
  });
