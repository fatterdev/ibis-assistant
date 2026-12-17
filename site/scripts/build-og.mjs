// Open Graph images for every route: a 1200x630 PNG rendered from an SVG
// template with sharp, with the real Ibis mark composited on top. Deterministic:
// the SVG carries only manifest/site data (no dates, no randomness). Output:
// site/public/og/<slug>.png (gitignored), copied into dist/ by Astro.
import fs from "node:fs";
import path from "node:path";
import url from "node:url";
import sharp from "sharp";
import { translationEntries, translationTitle } from "../src/data/i18n.mjs";
import { items, itemBySlug, sections } from "../src/data/manifest.mjs";
import { site } from "../src/data/site.mjs";
import { OG_SIZE, ogFileFor } from "../src/data/og.mjs";

const here = path.dirname(url.fileURLToPath(import.meta.url));
const siteRoot = path.resolve(here, "..");
const repoRoot = path.resolve(siteRoot, "..");
const outputRoot = path.join(siteRoot, "public", "og");
const logoPath = path.join(repoRoot, "docs", "assets", "logo.svg");

const sectionLabels = new Map(sections.map((section) => [section.id, section.label]));

/** Pages that are not manifest items but still get a card image. */
const extraPages = [
  { slug: "quickstart", section: "Product", title: "Quickstart" },
  { slug: "connect", section: "Product", title: "Connect your client" },
  { slug: "features", section: "Product", title: "Feature tour" },
  { slug: "features/memory", section: "Features", title: "Typed memory" },
  { slug: "features/forensics", section: "Features", title: "Forensics" },
  { slug: "features/logs", section: "Features", title: "Log analysis" },
  { slug: "features/tickets", section: "Features", title: "Tickets and PRs" },
  { slug: "features/activity", section: "Features", title: "Activity and operations" },
  { slug: "features/cli", section: "Features", title: "Command line" },
  { slug: "team-server", section: "Share", title: "Team server" },
  { slug: "security", section: "Trust", title: "Security and privacy" },
  { slug: "changelog", section: "Project", title: "Changelog" },
  { slug: "roadmap", section: "Project", title: "Roadmap" },
  { slug: "about", section: "Project", title: "About Ibis Assistant" },
  { slug: "license", section: "Project", title: "License and notices" },
];

// One card per real translation too: the title is the translated H1, the
// kicker stays the English section label (the sidebar uses the same rule).
const translatedPages = translationEntries().map((entry) => {
  const item = itemBySlug.get(entry.slug);
  return {
    slug: entry.slug,
    locale: entry.locale,
    section: item ? sectionLabels.get(item.section) ?? "Documentation" : "Documentation",
    title: translationTitle(entry) ?? entry.slug,
  };
});

const routes = [
  {
    slug: "",
    section: "Product",
    title: "Living project memory for real codebases.",
  },
  ...items.map((item) => ({
    slug: item.slug,
    section: sectionLabels.get(item.section) ?? "Documentation",
    title: item.title ?? item.slug,
  })),
  ...translatedPages,
  ...extraPages,
];

const FONT = "'DejaVu Sans', Arial, 'Helvetica Neue', Helvetica, sans-serif";
const COLORS = {
  bg: "#06282B",
  panel: "#0B3A3D",
  hairline: "#145356",
  accent: "#2FA39A",
  accentDeep: "#1F7F78",
  paper: "#F7F2E7",
  muted: "#8FB8B4",
};

function escapeXml(value) {
  return String(value)
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&apos;");
}

/**
 * Greedy word wrap with a conservative advance estimate for the sans stack
 * (0.56 em average for the bold title). The title is capped at three lines and
 * a trailing ellipsis, so an overlong manifest title never overflows the card.
 */
function wrap(text, { maxWidth, fontSize, factor, maxLines }) {
  const lines = [];
  let current = "";
  for (const word of text.split(/\s+/)) {
    const candidate = current ? `${current} ${word}` : word;
    if (candidate.length * fontSize * factor <= maxWidth || !current) {
      current = candidate;
    } else {
      lines.push(current);
      current = word;
    }
    if (lines.length === maxLines) break;
  }
  if (current && lines.length < maxLines) lines.push(current);
  if (lines.length === maxLines) {
    const consumed = lines.join(" ");
    if (consumed.length < text.length) {
      lines[maxLines - 1] = `${lines[maxLines - 1].replace(/[\s,.;:]+$/, "")}…`;
    }
  }
  return lines;
}

function template({ section, title }) {
  const titleLines = wrap(title, {
    maxWidth: 1010,
    fontSize: 58,
    factor: 0.54,
    maxLines: 3,
  });
  const titleStart = titleLines.length === 3 ? 268 : titleLines.length === 2 ? 292 : 318;
  const titleTspans = titleLines
    .map(
      (line, index) =>
        `<tspan x="188" y="${titleStart + index * 72}">${escapeXml(line)}</tspan>`
    )
    .join("");

  return `<svg xmlns="http://www.w3.org/2000/svg" width="${OG_SIZE.width}" height="${OG_SIZE.height}" viewBox="0 0 ${OG_SIZE.width} ${OG_SIZE.height}">
  <rect width="${OG_SIZE.width}" height="${OG_SIZE.height}" fill="${COLORS.bg}"/>
  <rect x="0" y="0" width="${OG_SIZE.width}" height="6" fill="${COLORS.accent}"/>
  <g stroke="${COLORS.panel}" stroke-width="1">
    ${Array.from({ length: 12 }, (_, index) => `<line x1="${72 + index * 96}" y1="180" x2="${72 + index * 96}" y2="500"/>`).join("\n    ")}
  </g>
  <rect x="72" y="64" width="96" height="96" rx="24" fill="${COLORS.panel}" stroke="${COLORS.hairline}" stroke-width="1.5"/>
  <text x="188" y="106" font-family="${FONT}" font-size="24" font-weight="700" letter-spacing="2.4" fill="${COLORS.accent}">${escapeXml(
    section.toUpperCase()
  )}</text>
  <text x="188" y="140" font-family="${FONT}" font-size="22" fill="${COLORS.muted}">Ibis Assistant</text>
  <rect x="188" y="${titleStart - 56}" width="88" height="8" rx="4" fill="${COLORS.accentDeep}"/>
  <text font-family="${FONT}" font-size="58" font-weight="700" letter-spacing="-1.2" fill="${COLORS.paper}">${titleTspans}</text>
  <line x1="72" y1="528" x2="${OG_SIZE.width - 72}" y2="528" stroke="${COLORS.hairline}" stroke-width="1.5"/>
  <text x="72" y="576" font-family="${FONT}" font-size="22" fill="${COLORS.muted}">${escapeXml(
    site.description.split(":")[0]
  )}</text>
  <text x="${OG_SIZE.width - 72}" y="576" text-anchor="end" font-family="${FONT}" font-size="22" fill="${COLORS.muted}">${escapeXml(
    `${site.name} · ${site.license}`
  )}</text>
</svg>`;
}

if (!fs.existsSync(logoPath)) {
  console.error(`build-og: missing logo: ${path.relative(repoRoot, logoPath)}`);
  process.exit(1);
}

fs.rmSync(outputRoot, { recursive: true, force: true });
fs.mkdirSync(outputRoot, { recursive: true });

const logo = await sharp(logoPath, { density: 384 })
  .resize(96, 96, { fit: "cover" })
  .png()
  .toBuffer();

let written = 0;
for (const route of routes) {
  const background = await sharp(Buffer.from(template(route)), { density: 72 })
    .png({ compressionLevel: 9, effort: 7 })
    .toBuffer();
  const destination = path.join(outputRoot, ogFileFor(route.slug, route.locale));
  await sharp(background)
    .composite([{ input: logo, top: 64, left: 72 }])
    .png({ compressionLevel: 9, effort: 7 })
    .toFile(destination);
  written += 1;
}

console.log(`build-og: ${written} image(s) -> public/og/ (${OG_SIZE.width}x${OG_SIZE.height})`);
