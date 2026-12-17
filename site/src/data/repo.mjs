// Repository paths for pages that read a public source file at build time
// (LICENSE, NOTICE, CHANGELOG, the docs index). Site pages never import private
// sources: everything here is allowlisted (public-paths.txt) and referenced by
// name in docs/.
//
// Astro bundles page modules before prerendering, so `import.meta.url` points at
// the bundled chunk - the build always runs from site/ (npm scripts and CI's
// working-directory), and that is the anchor used here.
import fs from "node:fs";
import path from "node:path";

export const siteRoot = process.cwd();
if (!fs.existsSync(path.join(siteRoot, "astro.config.mjs"))) {
  throw new Error(
    `repo.mjs: expected to run from the site/ directory, got ${siteRoot} (run npm scripts from site/)`
  );
}
export const repoRoot = path.resolve(siteRoot, "..");

export function readRepoFile(relative) {
  return fs.readFileSync(path.join(repoRoot, relative), "utf8").replace(/\r\n?/g, "\n");
}

export function readRepoJson(relative) {
  return JSON.parse(readRepoFile(relative));
}
