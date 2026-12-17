// Generates the Starlight docs collection from docs/ and the manifest.
// docs/ stays the only source: this script injects frontmatter, strips the
// duplicate H1, rewrites links and copies referenced public files. The output
// directory is gitignored and rebuilt on every build.
//
// Real translations are read from site/translations/<locale>/<slug>.md and
// generated into src/content/docs/<locale>/<slug>.md. A locale is generated
// only when it has at least one translation (src/data/i18n.mjs); untranslated
// pages fall back to the English entry through Starlight.
import fs from "node:fs";
import path from "node:path";
import url from "node:url";
import { enabledLocales, readTranslation, translationEntries } from "../src/data/i18n.mjs";
import { sections, items, itemBySlug } from "../src/data/manifest.mjs";
import { siteUrl } from "../src/data/site.mjs";
import { ogUrlFor } from "../src/data/og.mjs";
import { jsonLdHead, socialHead, techArticleLd } from "../src/data/structured-data.mjs";
import { findDescription, findH1 } from "./docs-text.mjs";
import { createLinkRewriter, readAllowlist } from "./rewrite-links.mjs";

const here = path.dirname(url.fileURLToPath(import.meta.url));
const siteRoot = path.resolve(here, "..");
const repoRoot = path.resolve(siteRoot, "..");
const contentRoot = path.join(siteRoot, "src", "content", "docs");
const filesRoot = path.join(siteRoot, "public", "files");

const allowlist = readAllowlist(repoRoot);
const rewriter = createLinkRewriter({ repoRoot, siteRoot, items, allowlist });

function readSource(relative) {
  const absolute = path.join(repoRoot, relative);
  if (!fs.existsSync(absolute)) {
    throw new Error(`source does not exist: ${relative}`);
  }
  return fs.readFileSync(absolute, "utf8").replace(/\r\n?/g, "\n");
}

function frontmatter(item, title, description, locale) {
  const imageUrl = new URL(ogUrlFor(item.slug, locale), `${siteUrl}/`).href;
  const head = [
    ...socialHead({ imageUrl, title, description }),
    ...jsonLdHead(techArticleLd({ title, description, slug: item.slug, locale })),
  ];
  const lines = ["---", `title: ${JSON.stringify(title)}`];
  if (description) lines.push(`description: ${JSON.stringify(description)}`);
  lines.push("sidebar:", `  order: ${item.order}`);
  lines.push(`head: ${JSON.stringify(head)}`);
  lines.push("---", "");
  return lines.join("\n");
}

function removeH1(lines, h1Index) {
  const copy = [...lines];
  copy.splice(h1Index, 1);
  // Collapse the blank line the H1 leaves behind, keeping the body readable.
  if (copy[h1Index] === "" && copy[h1Index - 1] === "") copy.splice(h1Index, 1);
  return copy;
}

function syncItem(item) {
  const source = readSource(item.source);
  const lines = source.split("\n");
  const h1 = findH1(lines);
  const title = item.title ?? h1?.title;
  if (!title) {
    throw new Error(`${item.source}: no title in the manifest and no H1 to fall back to`);
  }
  const description = h1 ? findDescription(lines, h1.index) : "";
  const bodyLines = h1 ? removeH1(lines, h1.index) : lines;
  const body = rewriter.rewrite(bodyLines.join("\n"), item.source);
  const generated =
    frontmatter(item, title, description) +
    `<!-- Generated from ${item.source} by site/scripts/sync-docs.mjs. Do not edit. -->\n\n` +
    `${body.replace(/^\n+/, "")}\n`;

  const destination = path.join(contentRoot, `${item.slug}.md`);
  fs.mkdirSync(path.dirname(destination), { recursive: true });
  fs.writeFileSync(destination, generated, "utf8");
  return item.slug;
}

/**
 * One translated page. The file is plain Markdown with a translated H1 (no
 * frontmatter); its links resolve as if it were the English source, so a
 * translator can copy the English body and keep every relative link working.
 */
function syncTranslation(entry) {
  const item = itemBySlug.get(entry.slug);
  if (!item) {
    throw new Error(`${entry.source}: slug is not in the manifest (${entry.slug})`);
  }
  const lines = readTranslation(entry).split("\n");
  const h1 = findH1(lines);
  if (!h1) throw new Error(`${entry.source}: a translation needs an H1 title`);
  const description = findDescription(lines, h1.index);
  const bodyLines = removeH1(lines, h1.index);
  const body = rewriter.rewrite(bodyLines.join("\n"), item.source, { locale: entry.locale });
  const generated =
    frontmatter(item, h1.title, description, entry.locale) +
    `<!-- Generated from ${entry.source} by site/scripts/sync-docs.mjs. Do not edit. -->\n\n` +
    `${body.replace(/^\n+/, "")}\n`;

  const destination = path.join(contentRoot, entry.locale, `${entry.slug}.md`);
  fs.mkdirSync(path.dirname(destination), { recursive: true });
  fs.writeFileSync(destination, generated, "utf8");
  return `${entry.locale}/${entry.slug}`;
}

fs.rmSync(contentRoot, { recursive: true, force: true });
fs.rmSync(filesRoot, { recursive: true, force: true });
fs.mkdirSync(contentRoot, { recursive: true });

const written = [];
for (const section of sections) {
  const ordered = [...section.items].sort((a, b) => a.order - b.order);
  for (const item of ordered) {
    try {
      written.push(syncItem(item));
    } catch (error) {
      console.error(`sync-docs: ${error.message}`);
      process.exit(1);
    }
  }
}

let translated = 0;
for (const locale of enabledLocales()) {
  const entries = translationEntries().filter((entry) => entry.locale === locale.code);
  for (const entry of entries) {
    try {
      written.push(syncTranslation(entry));
      translated += 1;
    } catch (error) {
      console.error(`sync-docs: ${error.message}`);
      process.exit(1);
    }
  }
}

const copied = [...new Set(rewriter.copied)].sort();
const warnings = [...new Set(rewriter.warnings)].sort();

const translationNote = translated > 0 ? `, ${translated} translated` : "";
console.log(`sync-docs: ${written.length} page(s)${translationNote}, ${copied.length} copied file(s)`);
for (const warning of warnings) console.warn(`  warning: ${warning}`);
