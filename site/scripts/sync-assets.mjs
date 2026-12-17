// Copies the site artwork from the repository docs/assets/ and the committed
// screenshots into the generated site/src/assets/ folder (gitignored). Astro
// processes these through astro:assets, so the site never references a remote
// image or a committed duplicate.
import fs from "node:fs";
import path from "node:path";
import url from "node:url";

const here = path.dirname(url.fileURLToPath(import.meta.url));
const siteRoot = path.resolve(here, "..");
const repoRoot = path.resolve(siteRoot, "..");
const targetRoot = path.join(siteRoot, "src", "assets");
const shotsRoot = path.join(siteRoot, "assets", "shots");

const repoFiles = [
  { source: path.join(repoRoot, "docs", "assets", "logo.svg"), target: "logo.svg" },
  { source: path.join(repoRoot, "docs", "assets", "logo.png"), target: "logo.png" },
  { source: path.join(repoRoot, "docs", "assets", "social-preview.png"), target: "social-preview.png" },
];

// Starlight always emits a favicon link; serve the logo as the site icon. It is
// generated, not committed (site/public/favicon.svg is gitignored).
const publicFiles = [
  { source: path.join(repoRoot, "docs", "assets", "logo.svg"), target: "favicon.svg" },
];

fs.rmSync(targetRoot, { recursive: true, force: true });
fs.mkdirSync(targetRoot, { recursive: true });

let copied = 0;
for (const file of repoFiles) {
  if (!fs.existsSync(file.source)) {
    console.error(`sync-assets: missing source asset: ${path.relative(repoRoot, file.source)}`);
    process.exit(1);
  }
  const destination = path.join(targetRoot, file.target);
  fs.mkdirSync(path.dirname(destination), { recursive: true });
  fs.copyFileSync(file.source, destination);
  copied += 1;
}

if (fs.existsSync(shotsRoot)) {
  for (const entry of fs.readdirSync(shotsRoot, { withFileTypes: true })) {
    if (!entry.isFile() || !/\.(png|webp|avif)$/i.test(entry.name)) continue;
    const source = path.join(shotsRoot, entry.name);
    const destination = path.join(targetRoot, "shots", entry.name);
    fs.mkdirSync(path.dirname(destination), { recursive: true });
    fs.copyFileSync(source, destination);
    copied += 1;
  }
}

for (const file of publicFiles) {
  if (!fs.existsSync(file.source)) {
    console.error(`sync-assets: missing source asset: ${path.relative(repoRoot, file.source)}`);
    process.exit(1);
  }
  const destination = path.join(siteRoot, "public", file.target);
  fs.mkdirSync(path.dirname(destination), { recursive: true });
  fs.copyFileSync(file.source, destination);
  copied += 1;
}

console.log(`sync-assets: ${copied} asset(s) -> src/assets/ + public/`);
