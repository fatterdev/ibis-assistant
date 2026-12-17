// Content gate: the manifest is valid, every source exists, nothing private
// leaks in, and every source is covered by the public export allowlist.
// Run before sync-docs; failures list every problem, never just the first.
import fs from "node:fs";
import path from "node:path";
import url from "node:url";
import { sections, items } from "../src/data/manifest.mjs";
import { isDenied, normalizeRepoPath, readAllowlist } from "./rewrite-links.mjs";

const here = path.dirname(url.fileURLToPath(import.meta.url));
const siteRoot = path.resolve(here, "..");
const repoRoot = path.resolve(siteRoot, "..");

const errors = [];
const fail = (message) => errors.push(message);

const sectionIds = new Set();
const slugs = new Set();
const sources = new Set();

for (const section of sections) {
  if (!section.id || !/^[a-z0-9-]+$/.test(section.id)) {
    fail(`section id is invalid: ${JSON.stringify(section.id)}`);
  }
  if (sectionIds.has(section.id)) fail(`duplicate section id: ${section.id}`);
  sectionIds.add(section.id);

  if (!section.label) fail(`section ${section.id} has no label`);
  if (!Array.isArray(section.items) || section.items.length === 0) {
    fail(`section ${section.id} has no items`);
  }

  for (const item of section.items ?? []) {
    const label = `${section.id}/${item.slug ?? "(no slug)"}`;
    if (typeof item.slug !== "string" || item.slug.length === 0) {
      fail(`${label}: slug is required`);
      continue;
    }
    if (
      item.slug.startsWith("/") ||
      item.slug.endsWith("/") ||
      item.slug.includes("//") ||
      item.slug.split("/").some((part) => part === "" || part === "." || part === "..") ||
      !/^[a-z0-9/_-]+$/.test(item.slug)
    ) {
      fail(`${label}: slug is not a clean lowercase route (${item.slug})`);
    }
    if (slugs.has(item.slug)) fail(`duplicate slug: ${item.slug}`);
    slugs.add(item.slug);

    if (typeof item.source !== "string" || item.source.length === 0) {
      fail(`${label}: source is required`);
      continue;
    }
    const source = normalizeRepoPath(item.source);
    if (source !== item.source) {
      fail(`${label}: source must be a normalized repo-relative path (${item.source})`);
    }
    if (path.isAbsolute(item.source) || item.source.includes("..")) {
      fail(`${label}: source must be relative and must not contain .. (${item.source})`);
    }
    if (sources.has(source)) fail(`duplicate source: ${source}`);
    sources.add(source);

    const absolute = path.join(repoRoot, source);
    if (!fs.existsSync(absolute)) {
      fail(`${label}: source does not exist: ${source}`);
    } else if (!fs.statSync(absolute).isFile()) {
      fail(`${label}: source is not a file: ${source}`);
    }

    if (isDenied(source)) fail(`${label}: source is on the private deny list: ${source}`);

    if (typeof item.order !== "number" || !Number.isFinite(item.order)) {
      fail(`${label}: order must be a finite number`);
    }
    if (item.title !== undefined && (typeof item.title !== "string" || !item.title.trim())) {
      fail(`${label}: title must be a non-empty string when present`);
    }
  }
}

const allowlist = readAllowlist(repoRoot);
if (allowlist.exists) {
  if (!allowlist.entries.includes("site")) {
    fail(
      "public-paths.txt does not include the `site` entry; add a line with `site` " +
        "so the public export carries the site sources"
    );
  }
  for (const item of items) {
    const source = normalizeRepoPath(item.source);
    const covered = allowlist.entries.some(
      (entry) => source === entry || source.startsWith(`${entry}/`)
    );
    if (!covered) {
      fail(`source is not covered by public-paths.txt: ${source}`);
    }
  }
}

if (errors.length > 0) {
  console.error(`check-content: ${errors.length} problem(s)`);
  for (const error of errors) console.error(`  - ${error}`);
  process.exit(1);
}

const ordered = items.map((item) => item.slug);
console.log(
  `check-content: ${items.length} routes in ${sections.length} sections` +
    ` (${ordered[0]} … ${ordered[ordered.length - 1]})`
);
