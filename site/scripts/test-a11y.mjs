// Accessibility gate: Playwright + axe-core on the built site. Fails on any
// serious or critical WCAG A/AA violation. The gate runs the landing page, the
// product pages, a docs page and the license page in both color schemes.
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import url from "node:url";
import { createRequire } from "node:module";
import { chromium } from "playwright-core";
import { enabledLocales } from "../src/data/i18n.mjs";
import { basePath } from "../src/data/site.mjs";

const here = path.dirname(url.fileURLToPath(import.meta.url));
const siteRoot = path.resolve(here, "..");
const distRoot = path.join(siteRoot, "dist");
const require = createRequire(import.meta.url);

if (!fs.existsSync(distRoot)) {
  console.error("test-a11y: site/dist does not exist; run `npm run build` first");
  process.exit(1);
}

const defaultRoutes = [
  "/",
  "/quickstart/",
  "/connect/",
  "/features/",
  "/features/memory/",
  "/features/forensics/",
  "/features/logs/",
  "/features/tickets/",
  "/features/activity/",
  "/features/cli/",
  "/team-server/",
  "/security/",
  "/about/",
  "/roadmap/",
  "/docs/",
  "/docs/memory/",
  "/changelog/",
  "/license/",
  ...enabledLocales().map((locale) => `/${locale.code}/docs/`),
].join(",");

const routes = (process.env.A11Y_ROUTES ?? defaultRoutes)
  .split(",")
  .map((route) => route.trim())
  .filter(Boolean);

const mime = new Map([
  [".html", "text/html; charset=utf-8"],
  [".css", "text/css; charset=utf-8"],
  [".js", "text/javascript; charset=utf-8"],
  [".mjs", "text/javascript; charset=utf-8"],
  [".json", "application/json; charset=utf-8"],
  [".svg", "image/svg+xml"],
  [".png", "image/png"],
  [".jpg", "image/jpeg"],
  [".jpeg", "image/jpeg"],
  [".webp", "image/webp"],
  [".avif", "image/avif"],
  [".woff", "font/woff"],
  [".woff2", "font/woff2"],
  [".xml", "application/xml; charset=utf-8"],
  [".txt", "text/plain; charset=utf-8"],
  [".ico", "image/x-icon"],
]);

function stripBase(pathname) {
  if (basePath === "/") return pathname;
  if (pathname === basePath) return "/";
  if (pathname.startsWith(`${basePath}/`)) return pathname.slice(basePath.length);
  return null;
}

function resolveFile(pathname) {
  const clean = decodeURIComponent(pathname);
  const relative = clean.replace(/^\/+/, "");
  const candidates = clean.endsWith("/")
    ? [path.posix.join(relative, "index.html")]
    : [relative, `${relative}.html`, path.posix.join(relative, "index.html")];
  for (const candidate of candidates) {
    const absolute = path.resolve(distRoot, candidate);
    if (absolute.startsWith(distRoot) && fs.existsSync(absolute) && fs.statSync(absolute).isFile()) {
      return absolute;
    }
  }
  return null;
}

const server = http.createServer((request, response) => {
  const requestUrl = new URL(request.url ?? "/", "http://127.0.0.1");
  const stripped = stripBase(requestUrl.pathname);
  if (stripped === null) {
    response.writeHead(404, { "Content-Type": "text/plain; charset=utf-8" });
    response.end("not found");
    return;
  }
  const file = resolveFile(stripped);
  if (!file) {
    const notFound = path.join(distRoot, "404.html");
    if (fs.existsSync(notFound)) {
      response.writeHead(404, { "Content-Type": "text/html; charset=utf-8" });
      response.end(fs.readFileSync(notFound));
    } else {
      response.writeHead(404, { "Content-Type": "text/plain; charset=utf-8" });
      response.end("not found");
    }
    return;
  }
  response.writeHead(200, {
    "Content-Type": mime.get(path.extname(file).toLowerCase()) ?? "application/octet-stream",
  });
  response.end(fs.readFileSync(file));
});

const port = await new Promise((resolve, reject) => {
  server.once("error", reject);
  server.listen(0, "127.0.0.1", () => resolve(server.address().port));
});

const baseUrl = `http://127.0.0.1:${port}`;

const executableCandidates = [
  process.env.A11Y_EXECUTABLE,
  "C:/Program Files/Google/Chrome/Application/chrome.exe",
  "C:/Program Files (x86)/Google/Chrome/Application/chrome.exe",
  "C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe",
  "C:/Program Files/Microsoft/Edge/Application/msedge.exe",
  "/usr/bin/google-chrome",
  "/usr/bin/chromium",
  "/usr/bin/chromium-browser",
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
].filter(Boolean);

async function launchBrowser() {
  const attempts = [];
  if (process.env.A11Y_CHANNEL) attempts.push({ channel: process.env.A11Y_CHANNEL });
  attempts.push({ channel: "chrome" }, { channel: "msedge" });
  for (const executablePath of executableCandidates) {
    if (fs.existsSync(executablePath)) attempts.push({ executablePath });
  }
  const failures = [];
  for (const options of attempts) {
    try {
      return await chromium.launch({ headless: true, ...options });
    } catch (error) {
      failures.push(`${options.channel ?? options.executablePath}: ${error.message.split("\n")[0]}`);
    }
  }
  throw new Error(`no usable Chromium browser found:\n  ${failures.join("\n  ")}`);
}

const axeSource = fs.readFileSync(require.resolve("axe-core/axe.min.js"), "utf8");
const tags = ["wcag2a", "wcag2aa", "wcag21a", "wcag21aa", "wcag22aa"];

let browser;
const failures = [];
let checks = 0;

try {
  browser = await launchBrowser();
  const page = await browser.newPage({ viewport: { width: 1280, height: 900 } });

  for (const route of routes) {
    const target = new URL(
      `${basePath === "/" ? "" : basePath}${route.startsWith("/") ? route : `/${route}`}`,
      baseUrl
    ).href;
    for (const colorScheme of ["dark", "light"]) {
      await page.goto(target, { waitUntil: "load" });
      await page.evaluate((scheme) => {
        document.documentElement.dataset.theme = scheme;
      }, colorScheme);
      await page.waitForTimeout(1000);
      await page.addScriptTag({ content: axeSource });
      const result = await page.evaluate(
        async (runTags) =>
          // @ts-expect-error axe is injected by the test.
          await window.axe.run(document, { runOnly: { type: "tag", values: runTags } }),
        tags
      );
      checks += 1;
      const serious = result.violations.filter(
        (violation) => violation.impact === "serious" || violation.impact === "critical"
      );
      if (serious.length > 0) {
        for (const violation of serious) {
          failures.push(
            `${route} (${colorScheme}): ${violation.id} [${violation.impact}] ${violation.help}\n` +
              violation.nodes.map((node) => `    ${node.target.join(" ")}`).join("\n")
          );
        }
      } else {
        console.log(`  ok  ${route} (${colorScheme})`);
      }
    }
  }
} catch (error) {
  failures.push(error.message);
} finally {
  await browser?.close();
  await new Promise((resolve) => server.close(resolve));
}

if (failures.length > 0) {
  console.error(`\ntest-a11y: ${failures.length} serious/critical problem(s)`);
  for (const failure of failures) console.error(`  - ${failure}`);
  process.exit(1);
}

console.log(`\ntest-a11y: ${checks} page/scheme check(s) passed`);
