// Shared link rewriter for the docs pipeline (sync-docs) and the content gate
// (check-content). One rule set, no hand-fixed links:
//
//   manifest Markdown          -> /<slug>/ (+ #anchor)
//   LICENSE / NOTICE           -> /license/ (the generated license page)
//   any other public file      -> copied to public/files/<repo path>
//   http(s), mailto:, #anchor  -> unchanged
//   a private repo path        -> the link is flattened to its label (prose
//                                 stays, no dead/private link ships)
//   anything else              -> blocking error with file + link
//
// "Public" means: the file exists, is covered by public-paths.txt and is not
// matched by the private deny list. The manifest owns routes and the sidebar;
// public-paths.txt owns what may leave the repository.
import fs from "node:fs";
import path from "node:path";
import { withBase, basePath, site } from "../src/data/site.mjs";

/** Hard-coded private deny list (independent of the allowlist). */
export const DENY_FILES = [
  "AGENTS.md",
  "public-paths.txt",
  "opencode.jsonc",
  "history.txt",
  "surreal4.exe",
  "copilot-instructions.md",
  "ai_generalization_proposal.md",
  "cli_and_wizard_proposal.md",
  "log_analysis_extension_proposal.md",
  "log_analysis_implementation_instructions.md",
  "temporal_freshness_plan_antigravity_review.md",
  "changelog_20260507.md",
  "changelog_20260918.md",
  "changelog_20260919.md",
  "changelog_20261009.md",
  "docs/REPO-WORKFLOW.md",
];

export const DENY_DIRS = [
  "docs/planning",
  "docs/superpowers",
  ".ibis",
  ".cursor",
  "target",
  "dist",
  "artifacts",
  ".r2-smoke-data",
  ".r7-pretest",
];

const EXTERNAL = /^(?:[a-z][a-z0-9+.-]*:|\/\/|#)/i;
const FENCE = /^\s{0,3}(`{3,}|~{3,})/;

export function toPosix(value) {
  return value.split(path.sep).join("/");
}

export function normalizeRepoPath(value) {
  return toPosix(path.posix.normalize(value)).replace(/^\.\//, "");
}

export function isDenied(repoPath) {
  const rel = normalizeRepoPath(repoPath);
  if (DENY_FILES.includes(rel)) return true;
  if (DENY_DIRS.some((dir) => rel === dir || rel.startsWith(`${dir}/`))) return true;
  return false;
}

export function readAllowlist(repoRoot) {
  const file = path.join(repoRoot, "public-paths.txt");
  if (!fs.existsSync(file)) return { exists: false, entries: [] };
  const entries = fs
    .readFileSync(file, "utf8")
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line && !line.startsWith("#"))
    .map((line) => normalizeRepoPath(line.replace(/\/+$/, "")));
  return { exists: true, entries };
}

export function isAllowlisted(repoPath, allowlist) {
  if (!allowlist.exists) return true;
  const rel = normalizeRepoPath(repoPath);
  return allowlist.entries.some((entry) => rel === entry || rel.startsWith(`${entry}/`));
}

export function isPrivateRepoPath(repoPath, allowlist) {
  const rel = normalizeRepoPath(repoPath);
  return isDenied(rel) || !isAllowlisted(rel, allowlist);
}

export function assertPublishable(repoPath, allowlist, context = "") {
  const rel = normalizeRepoPath(repoPath);
  const suffix = context ? ` (linked from ${context})` : "";
  if (isDenied(rel)) {
    throw new Error(`private path is not publishable: ${rel}${suffix}`);
  }
  if (!isAllowlisted(rel, allowlist)) {
    throw new Error(`path is not in public-paths.txt: ${rel}${suffix}`);
  }
}

function prefixRootPath(url) {
  if (basePath === "/" || !url.startsWith("/") || url.startsWith("//")) return url;
  if (url === basePath || url.startsWith(`${basePath}/`)) return url;
  return `${basePath}${url}`;
}

function splitTarget(target) {
  const hash = target.indexOf("#");
  const anchor = hash === -1 ? "" : target.slice(hash);
  const withoutHash = hash === -1 ? target : target.slice(0, hash);
  const query = withoutHash.indexOf("?");
  return {
    pathname: query === -1 ? withoutHash : withoutHash.slice(0, query),
    search: query === -1 ? "" : withoutHash.slice(query),
    anchor,
  };
}

function routeFor(item, locale) {
  return withBase(locale ? `/${locale}/${item.slug}/` : `/${item.slug}/`);
}

/**
 * Build a rewriter bound to one repository + site checkout.
 * `items` is the manifest item list; `allowlist` comes from readAllowlist().
 * A translated page passes `{ locale }` to rewrite(): manifest links become
 * `/<locale>/<slug>/` (Starlight generates the fallback page for a slug that
 * has no translation), while copied files and non-doc pages stay shared.
 */
export function createLinkRewriter({ repoRoot, siteRoot, items, allowlist }) {
  const bySource = new Map(items.map((item) => [normalizeRepoPath(item.source), item]));
  const slugs = new Set(items.map((item) => item.slug));
  const publicRoot = path.join(siteRoot, "public", "files");
  const copied = [];
  const warnings = [];

  function copyPublicFile(repoPath, context) {
    assertPublishable(repoPath, allowlist, context);
    const source = path.join(repoRoot, repoPath);
    if (!fs.existsSync(source) || !fs.statSync(source).isFile()) {
      throw new Error(`linked file does not exist: ${repoPath} (linked from ${context})`);
    }
    const destination = path.join(publicRoot, repoPath);
    fs.mkdirSync(path.dirname(destination), { recursive: true });
    fs.copyFileSync(source, destination);
    copied.push(repoPath);
    return withBase(`/files/${repoPath}`);
  }

  function resolveDirectory(repoPath, context, locale) {
    const readme = normalizeRepoPath(path.posix.join(repoPath, "README.md"));
    const item = bySource.get(readme);
    if (item) return routeFor(item, locale);
    // A public directory without a manifest README is still useful context:
    // link to the repository tree instead of inventing a site route.
    if (!isPrivateRepoPath(repoPath, allowlist)) {
      warnings.push(`directory linked to the repository tree: ${repoPath}/ (from ${context})`);
      return `${site.repo}/tree/main/${repoPath}`;
    }
    throw new Error(
      `directory link has no manifest README: ${repoPath}/ (linked from ${context})`
    );
  }

  /**
   * A root-relative link inside a translated page: when it points at a
   * manifest slug, keep the reader in the locale (`/it/docs/...`), including
   * fallback pages. Root-relative links to non-doc pages (`/license/`) stay as
   * authored.
   */
  function localizeRootPath(pathname, locale) {
    if (!locale) return prefixRootPath(pathname);
    const prefixed = prefixRootPath(pathname);
    const stripped =
      basePath !== "/" && prefixed.startsWith(`${basePath}/`)
        ? prefixed.slice(basePath.length)
        : prefixed;
    const slug = stripped.replace(/^\/+|\/+$/g, "");
    if (slug && slugs.has(slug)) return withBase(`/${locale}/${slug}/`);
    return prefixed;
  }

  function rewriteTarget(target, sourceRel, context, locale) {
    if (EXTERNAL.test(target)) return target;

    const { pathname, search, anchor } = splitTarget(target);
    if (!pathname) return target; // same-page anchor

    if (pathname.startsWith("/")) {
      return `${localizeRootPath(pathname, locale)}${search}${anchor}`;
    }

    const sourceDir = path.posix.dirname(sourceRel);
    const resolved = normalizeRepoPath(path.posix.join(sourceDir, pathname));

    if (resolved === ".." || resolved.startsWith("../")) {
      throw new Error(`link escapes the repository: ${target} (linked from ${context})`);
    }

    const absolute = path.join(repoRoot, resolved);
    const isDirectory = fs.existsSync(absolute) && fs.statSync(absolute).isDirectory();
    if (isDirectory || pathname.endsWith("/")) {
      return `${resolveDirectory(resolved, context, locale)}${search}${anchor}`;
    }

    const item = bySource.get(resolved);
    if (item) return `${routeFor(item, locale)}${search}${anchor}`;

    if (resolved === "LICENSE" || resolved === "NOTICE") {
      return `${withBase("/license/")}${search}${anchor}`;
    }

    if (!fs.existsSync(absolute)) {
      throw new Error(`linked file does not exist: ${resolved} (linked from ${context})`);
    }

    if (/\.md$/i.test(resolved)) {
      warnings.push(`non-manifest Markdown copied as a raw file: ${resolved}`);
    }
    return `${copyPublicFile(resolved, context)}${search}${anchor}`;
  }

  /**
   * Rewrite a full inline link. A private target is flattened to its label so
   * the public page keeps the prose but never links to a private path.
   */
  function rewriteInlineLink(match, label, target, sourceRel, locale) {
    if (EXTERNAL.test(target)) return match;
    const { pathname } = splitTarget(target);
    if (!pathname || pathname.startsWith("/")) {
      return `[${label}](${rewriteTarget(target, sourceRel, sourceRel, locale)})`;
    }
    const resolved = normalizeRepoPath(path.posix.join(path.posix.dirname(sourceRel), pathname));
    const missingPrivate =
      !allowlist.exists &&
      /\.md$/i.test(resolved) &&
      !fs.existsSync(path.join(repoRoot, resolved));
    if (isPrivateRepoPath(resolved, allowlist) || missingPrivate) {
      warnings.push(`private link flattened: ${target} (linked from ${sourceRel})`);
      return label;
    }
    return `[${label}](${rewriteTarget(target, sourceRel, sourceRel, locale)})`;
  }

  function rewriteLine(line, sourceRel, locale) {
    // Inline code spans are literal content, never links.
    const codeSpans = [];
    const protectedLine = line.replace(/(`+)([\s\S]*?)\1/g, (match) => {
      const token = `\u0000CODE${codeSpans.length}\u0000`;
      codeSpans.push(match);
      return token;
    });

    let next = protectedLine.replace(
      /\[([^\]]+)\]\(([^)\s]+)\)/g,
      (match, label, target) => rewriteInlineLink(match, label, target, sourceRel, locale)
    );

    // Reference-style definitions: [id]: path. A private definition is dropped;
    // the docs in this repository use inline links only.
    next = next.replace(/^(\s*\[[^\]]+\]:\s*)(\S+)(\s*)$/, (match, open, target, tail) => {
      const { pathname } = splitTarget(target);
      if (pathname && !EXTERNAL.test(target) && !pathname.startsWith("/")) {
        const resolved = normalizeRepoPath(path.posix.join(path.posix.dirname(sourceRel), pathname));
        if (isPrivateRepoPath(resolved, allowlist)) {
          warnings.push(`private reference link dropped: ${target} (linked from ${sourceRel})`);
          return "";
        }
      }
      return `${open}${rewriteTarget(target, sourceRel, sourceRel, locale)}${tail}`;
    });

    return next.replace(/\u0000CODE(\d+)\u0000/g, (match, index) => codeSpans[Number(index)]);
  }

  function rewrite(markdown, sourceRel, { locale } = {}) {
    const normalizedSource = normalizeRepoPath(sourceRel);
    const lines = markdown.split(/\r?\n/);
    let fence = null;
    const output = lines.map((line) => {
      const fenceMatch = line.match(FENCE);
      if (fenceMatch) {
        if (!fence) {
          fence = fenceMatch[1][0];
        } else if (fenceMatch[1][0] === fence) {
          fence = null;
        }
        return line;
      }
      if (fence) return line;
      return rewriteLine(line, normalizedSource, locale);
    });
    return output.join("\n");
  }

  return { rewrite, copied, warnings };
}
