// Translation discovery for the docs collection.
//
// English is the default locale and lives at the site root: docs/ stays the
// only source for it. A real translation is one hand-written Markdown file per
// page under `site/translations/<locale>/<slug>.md` (slug = manifest slug, e.g.
// `docs/memory.md`). A locale exists only while it has at least one such file:
// there is no `/it/` tree and no language selector entry until a translator
// adds real content. Nothing here machine-translates anything.
//
// The site scripts (check-i18n, sync-docs, build-og) and astro.config.mjs share
// this module, so the locale list, the sidebar labels and the generated routes
// cannot drift.
import fs from "node:fs";
import path from "node:path";
import { siteRoot } from "./repo.mjs";
import { findH1 } from "../../scripts/docs-text.mjs";

/** The default locale: docs/ content, no URL prefix. */
export const defaultLocale = { code: "en", label: "English", lang: "en" };

/** Authored translations live here; the directory is committed and public. */
export const translationsRoot = path.join(siteRoot, "translations");

/** A language tag: `it`, `pt-BR`, `zh-CN`, ... (no paths, no spaces). */
export const LOCALE_CODE = /^[a-z]{2,3}(?:-[A-Za-z0-9]{2,8})*$/;

/** Endonyms for the locales we expect first; other codes use Intl.DisplayNames. */
const LOCALE_LABELS = new Map([["it", "Italiano"]]);

let entriesCache = null;
let localesCache = null;
const textCache = new Map();

function walk(directory, result = []) {
  for (const entry of fs.readdirSync(directory, { withFileTypes: true })) {
    const absolute = path.join(directory, entry.name);
    if (entry.isDirectory()) walk(absolute, result);
    else if (entry.isFile()) result.push(absolute);
  }
  return result;
}

function isTranslationFile(file) {
  const name = path.basename(file);
  return name.endsWith(".md") && !name.startsWith("_") && name.toLowerCase() !== "readme.md";
}

function scanTranslations() {
  if (!fs.existsSync(translationsRoot)) return [];
  const entries = [];
  for (const directory of fs.readdirSync(translationsRoot, { withFileTypes: true })) {
    if (!directory.isDirectory()) continue; // README.md and other notes
    const locale = directory.name;
    const localeRoot = path.join(translationsRoot, locale);
    for (const file of walk(localeRoot)) {
      if (!isTranslationFile(file)) continue;
      const relative = path.relative(localeRoot, file).split(path.sep).join("/");
      entries.push({
        locale,
        slug: relative.replace(/\.md$/, ""),
        file,
        source: `site/translations/${locale}/${relative}`,
      });
    }
  }
  return entries.sort(
    (a, b) => a.locale.localeCompare(b.locale) || a.slug.localeCompare(b.slug)
  );
}

/** Every authored translation file, sorted by locale then slug. */
export function translationEntries() {
  if (entriesCache === null) entriesCache = scanTranslations();
  return entriesCache;
}

/** Normalized Markdown for one translation entry (cached per build). */
export function readTranslation(entry) {
  if (!textCache.has(entry.file)) {
    textCache.set(entry.file, fs.readFileSync(entry.file, "utf8").replace(/\r\n?/g, "\n"));
  }
  return textCache.get(entry.file);
}

/** The translated page title (first H1), or null when the file has none. */
export function translationTitle(entry) {
  return findH1(readTranslation(entry).split("\n"))?.title ?? null;
}

/** Endonym for a locale code, falling back to the code itself. */
export function localeLabel(code) {
  if (LOCALE_LABELS.has(code)) return LOCALE_LABELS.get(code);
  try {
    // The locale's own name for itself (endonym), e.g. Deutsch, 中文, Italiano.
    const label = new Intl.DisplayNames([code], { type: "language" }).of(code);
    if (label) return label;
  } catch {
    // Unknown to Intl: keep the code, the gate reports invalid codes.
  }
  return code;
}

/**
 * Locales that have at least one real translation. Empty until a translator
 * commits a file, which is why the site ships English only.
 */
export function enabledLocales() {
  if (localesCache === null) {
    const codes = [...new Set(translationEntries().map((entry) => entry.locale))]
      .filter((code) => code !== defaultLocale.code && code !== "root" && LOCALE_CODE.test(code))
      .sort();
    localesCache = codes.map((code) => ({ code, label: localeLabel(code), lang: code }));
  }
  return localesCache;
}

/** The translation for one manifest slug in one locale, or null. */
export function translationFor(locale, slug) {
  return (
    translationEntries().find((entry) => entry.locale === locale && entry.slug === slug) ?? null
  );
}
