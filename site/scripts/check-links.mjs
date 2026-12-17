// Internal link gate over the built site. Every root-relative URL must resolve
// to a file in dist/, and every #anchor must exist in the target HTML. External
// links are intentionally not fetched (the site has no network dependency).
import fs from "node:fs";
import path from "node:path";
import url from "node:url";
import { basePath } from "../src/data/site.mjs";

const here = path.dirname(url.fileURLToPath(import.meta.url));
const siteRoot = path.resolve(here, "..");
const distRoot = path.join(siteRoot, "dist");

if (!fs.existsSync(distRoot)) {
  console.error("check-links: site/dist does not exist; run `npm run build` first");
  process.exit(1);
}

function walk(directory, result = []) {
  for (const entry of fs.readdirSync(directory, { withFileTypes: true })) {
    const absolute = path.join(directory, entry.name);
    if (entry.isDirectory()) walk(absolute, result);
    else if (entry.isFile()) result.push(absolute);
  }
  return result;
}

const files = walk(distRoot);
const htmlFiles = files.filter((file) => file.endsWith(".html"));
const htmlSet = new Set(htmlFiles.map((file) => path.resolve(file)));
const htmlByRelative = new Map(
  htmlFiles.map((file) => [path.relative(distRoot, file).split(path.sep).join("/"), file])
);

function decode(value) {
  try {
    return decodeURIComponent(value);
  } catch {
    return value;
  }
}

function isExternal(value) {
  return /^(?:[a-z][a-z0-9+.-]*:|\/\/|#)/i.test(value);
}

function stripBase(pathname) {
  if (basePath === "/") return pathname;
  if (pathname === basePath) return "/";
  if (pathname.startsWith(`${basePath}/`)) return pathname.slice(basePath.length);
  return null;
}

function resolveDistFile(pathname) {
  const clean = decode(pathname);
  const relative = clean.replace(/^\/+/, "");
  const candidates = [];
  if (!relative || clean.endsWith("/")) {
    candidates.push(path.posix.join(relative, "index.html"));
  } else {
    candidates.push(relative);
    candidates.push(`${relative}.html`);
    candidates.push(path.posix.join(relative, "index.html"));
  }
  for (const candidate of candidates) {
    const absolute = path.resolve(distRoot, candidate);
    if (absolute.startsWith(distRoot) && fs.existsSync(absolute) && fs.statSync(absolute).isFile()) {
      return absolute;
    }
  }
  return null;
}

const anchorsCache = new Map();
function anchorsOf(file) {
  if (anchorsCache.has(file)) return anchorsCache.get(file);
  const html = fs
    .readFileSync(file, "utf8")
    .replace(/<script\b[\s\S]*?<\/script>/gi, "")
    .replace(/<template\b[\s\S]*?<\/template>/gi, "");
  const anchors = new Set();
  for (const match of html.matchAll(/\b(?:id|name)="([^"]+)"/g)) anchors.add(match[1]);
  anchorsCache.set(file, anchors);
  return anchors;
}

const errors = [];
let checked = 0;

function checkUrl(rawUrl, sourceRelative, context) {
  const value = rawUrl.trim();
  if (!value || isExternal(value)) return;

  let pathname;
  let anchor = "";
  const hashIndex = value.indexOf("#");
  const withoutHash = hashIndex === -1 ? value : value.slice(0, hashIndex);
  if (hashIndex !== -1) anchor = decode(value.slice(hashIndex + 1));
  const queryIndex = withoutHash.indexOf("?");
  const withoutQuery = queryIndex === -1 ? withoutHash : withoutHash.slice(0, queryIndex);

  if (withoutQuery.startsWith("/")) {
    const stripped = stripBase(withoutQuery);
    if (stripped === null) {
      errors.push(`${sourceRelative}: ${context} misses the base path ${basePath}: ${value}`);
      return;
    }
    pathname = stripped;
  } else {
    const pageUrl = `${basePath === "/" ? "" : basePath}/${sourceRelative}`;
    const pageDirectory = sourceRelative.endsWith("index.html")
      ? pageUrl.slice(0, -"index.html".length)
      : path.posix.dirname(pageUrl);
    const resolved = path.posix.resolve(pageDirectory, withoutQuery);
    const stripped = stripBase(resolved);
    if (stripped === null) {
      errors.push(`${sourceRelative}: ${context} resolves outside the base path: ${value}`);
      return;
    }
    pathname = stripped;
  }

  checked += 1;
  const target = resolveDistFile(pathname);
  if (!target) {
    errors.push(`${sourceRelative}: ${context} target does not exist: ${value}`);
    return;
  }

  if (anchor && htmlSet.has(path.resolve(target))) {
    if (!anchorsOf(target).has(anchor)) {
      errors.push(`${sourceRelative}: ${context} missing anchor #${anchor}: ${value}`);
    }
  }
}

for (const [relative, file] of htmlByRelative) {
  // Script and template blocks carry client-side strings, not links.
  const html = fs
    .readFileSync(file, "utf8")
    .replace(/<script\b[\s\S]*?<\/script>/gi, "")
    .replace(/<template\b[\s\S]*?<\/template>/gi, "");

  for (const match of html.matchAll(/\b(href|src)="([^"]*)"/g)) {
    checkUrl(match[2].replace(/&amp;/g, "&"), relative, match[1]);
  }

  for (const match of html.matchAll(/\bsrcset="([^"]*)"/g)) {
    for (const candidate of match[1].split(",")) {
      const target = candidate.trim().split(/\s+/)[0];
      if (target) checkUrl(target, relative, "srcset");
    }
  }
}

if (errors.length > 0) {
  console.error(`check-links: ${errors.length} problem(s) across ${htmlByRelative.size} page(s)`);
  for (const error of errors.slice(0, 100)) console.error(`  - ${error}`);
  if (errors.length > 100) console.error(`  ... and ${errors.length - 100} more`);
  process.exit(1);
}

console.log(
  `check-links: ${checked} internal URL(s) across ${htmlByRelative.size} page(s) resolve`
);
