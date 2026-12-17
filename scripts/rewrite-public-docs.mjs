#!/usr/bin/env node
/**
 * Rewrites links to private docs (`planning/`, `superpowers/`) into plain text
 * in a public export. The private repository keeps the real links; the public
 * snapshot must not point at files that are intentionally not published.
 *
 * Usage: node scripts/rewrite-public-docs.mjs <export-root>
 */

import { readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const root = process.argv[2];
if (!root) {
  console.error("usage: node scripts/rewrite-public-docs.mjs <export-root>");
  process.exit(2);
}

const PRIVATE_LINK = /\[([^\]]+)\]\((?:\.\.\/)*(?:docs\/)?(?:planning|superpowers)\/[^)]*\)/g;

function walk(dir) {
  for (const entry of readdirSync(dir)) {
    const path = join(dir, entry);
    const stat = statSync(path);
    if (stat.isDirectory()) {
      if (entry === ".git" || entry === "node_modules" || entry === "target") continue;
      walk(path);
      continue;
    }
    if (!entry.endsWith(".md")) continue;
    const before = readFileSync(path, "utf8");
    const after = before.replace(PRIVATE_LINK, "$1");
    if (after !== before) {
      writeFileSync(path, after);
      console.log(`rewritten: ${path}`);
    }
  }
}

walk(root);
