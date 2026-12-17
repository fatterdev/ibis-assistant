// Translation gate. A locale exists only when site/translations/<locale>/ has
// at least one real, hand-written translation, so this gate is what keeps the
// site honest:
//
//   - the locale code is valid and is not `en` (English is the default root);
//   - the file maps to a manifest slug (translations never invent pages);
//   - the file is plain Markdown with an H1 title and a non-empty body;
//   - the body is not a copy of the English source (no fake translations).
//
// It runs before sync-docs in `npm run build`. With no translation files it
// reports English-only and passes.
import fs from "node:fs";
import path from "node:path";
import url from "node:url";
import { LOCALE_CODE, readTranslation, translationEntries } from "../src/data/i18n.mjs";
import { itemBySlug } from "../src/data/manifest.mjs";
import { findH1 } from "./docs-text.mjs";

const here = path.dirname(url.fileURLToPath(import.meta.url));
const siteRoot = path.resolve(here, "..");
const repoRoot = path.resolve(siteRoot, "..");

const errors = [];
const fail = (message) => errors.push(message);

function bodyWithoutH1(text) {
  const lines = text.split("\n");
  const h1 = findH1(lines);
  return (h1 ? lines.filter((_, index) => index !== h1.index) : lines).join("\n").trim();
}

function readEnglish(item) {
  const absolute = path.join(repoRoot, item.source);
  if (!fs.existsSync(absolute)) return null;
  return fs.readFileSync(absolute, "utf8").replace(/\r\n?/g, "\n");
}

const entries = translationEntries();
const seen = new Set();

for (const entry of entries) {
  const label = `${entry.locale}/${entry.slug}`;
  if (entry.locale === "en") {
    fail(`${label}: English is the default locale; edit docs/ instead of a translation`);
  }
  if (entry.locale === "root") {
    fail(`${label}: "root" is reserved for the default locale in the Starlight config`);
  }
  if (!LOCALE_CODE.test(entry.locale)) {
    fail(`${label}: locale is not a valid language tag (use e.g. it, pt-BR)`);
  }

  const key = `${entry.locale}\0${entry.slug}`;
  if (seen.has(key)) fail(`${label}: duplicate translation`);
  seen.add(key);

  const item = itemBySlug.get(entry.slug);
  if (!item) {
    fail(`${label}: slug is not in the manifest (src/data/manifest.mjs)`);
    continue;
  }

  const text = readTranslation(entry);
  if (text.trimStart().startsWith("---")) {
    fail(`${label}: translations are plain Markdown; put the title in the H1, not frontmatter`);
  }

  const h1 = findH1(text.split("\n"));
  if (!h1) fail(`${label}: a translation needs an H1 title`);
  const body = bodyWithoutH1(text);
  if (!body) fail(`${label}: a translation needs a body below the H1`);

  const english = readEnglish(item);
  if (english) {
    const englishBody = bodyWithoutH1(english);
    if (body && body === englishBody) {
      fail(`${label}: body is identical to ${item.source}; translate it or remove the file`);
    }
  }
}

if (errors.length > 0) {
  console.error(`check-i18n: ${errors.length} problem(s)`);
  for (const error of errors) console.error(`  - ${error}`);
  process.exit(1);
}

const locales = [...new Set(entries.map((entry) => entry.locale))].sort();
if (locales.length === 0) {
  console.log("check-i18n: English only (no translation files; /it/ and other locales are not published)");
} else {
  const counts = locales
    .map((locale) => `${locale} (${entries.filter((entry) => entry.locale === locale).length})`)
    .join(", ");
  console.log(`check-i18n: ${entries.length} translation(s) in ${counts}`);
}
