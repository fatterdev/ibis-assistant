// RSS feed for the changelog: CHANGELOG.md (Keep a Changelog) becomes
// site/public/changelog.xml. "Unreleased" is not a release and is excluded.
// Deterministic: pubDate comes from the release heading, lastBuildDate from the
// newest release - never the wall clock.
import fs from "node:fs";
import path from "node:path";
import url from "node:url";
import { basePath, site, siteUrl } from "../src/data/site.mjs";

const here = path.dirname(url.fileURLToPath(import.meta.url));
const siteRoot = path.resolve(here, "..");
const repoRoot = path.resolve(siteRoot, "..");
const sourceFile = path.join(repoRoot, "CHANGELOG.md");
const outputFile = path.join(siteRoot, "public", "changelog.xml");

const siteRootUrl = `${siteUrl}${basePath === "/" ? "/" : `${basePath}/`}`;
const changelogUrl = new URL("changelog/", siteRootUrl).href;
const feedUrl = new URL("changelog.xml", siteRootUrl).href;

function escapeXml(value) {
  return String(value)
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

function inline(text) {
  return escapeXml(text)
    .replace(/`([^`]+)`/g, "<code>$1</code>")
    .replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
}

/** Release body -> a small, deterministic HTML fragment (no Markdown engine). */
function bodyToHtml(lines) {
  const out = [];
  let list = [];
  let paragraph = [];

  const flushParagraph = () => {
    if (paragraph.length > 0) {
      out.push(`<p>${inline(paragraph.join(" "))}</p>`);
      paragraph = [];
    }
  };
  const flushList = () => {
    if (list.length > 0) {
      out.push(`<ul>${list.map((item) => `<li>${inline(item)}</li>`).join("")}</ul>`);
      list = [];
    }
  };

  for (const raw of lines) {
    const line = raw.trimEnd();
    if (!line.trim()) {
      flushParagraph();
      flushList();
      continue;
    }
    if (line.startsWith("### ")) {
      flushParagraph();
      flushList();
      out.push(`<h3>${escapeXml(line.slice(4))}</h3>`);
      continue;
    }
    if (line.startsWith("## ")) continue;
    if (line.startsWith("- ")) {
      flushParagraph();
      list.push(line.slice(2));
      continue;
    }
    if (/^\s{2,}\S/.test(raw) && list.length > 0) {
      list[list.length - 1] = `${list[list.length - 1]} ${line.trim()}`;
      continue;
    }
    flushList();
    paragraph.push(line.trim());
  }
  flushParagraph();
  flushList();
  return out.join("\n");
}

function parseReleases(markdown) {
  const lines = markdown.replace(/\r\n?/g, "\n").split("\n");
  const releases = [];
  let current = null;

  for (const line of lines) {
    const heading = line.match(/^##\s+\[([^\]]+)\]\s*(?:-\s*(\d{4}-\d{2}-\d{2}))?\s*$/);
    if (heading) {
      const [, version, date] = heading;
      current = {
        version,
        date,
        // "Unreleased" (or any heading without a date) is not a published release.
        released: Boolean(date) && version.toLowerCase() !== "unreleased",
        body: [],
      };
      releases.push(current);
      continue;
    }
    if (current) current.body.push(line);
  }

  return releases.filter((release) => release.released);
}

if (!fs.existsSync(sourceFile)) {
  console.error("build-rss: CHANGELOG.md does not exist");
  process.exit(1);
}

const markdown = fs.readFileSync(sourceFile, "utf8");
const releases = parseReleases(markdown);

if (releases.length === 0) {
  console.error("build-rss: no dated release found in CHANGELOG.md");
  process.exit(1);
}

const items = releases.map((release) => {
  const pubDate = new Date(`${release.date}T00:00:00Z`).toUTCString();
  const html = bodyToHtml(release.body).replace(/]]>/g, "]]&gt;");
  return [
    "    <item>",
    `      <title>${escapeXml(`${site.name} ${release.version}`)}</title>`,
    `      <link>${escapeXml(changelogUrl)}</link>`,
    `      <guid isPermaLink="false">${escapeXml(`${site.name}-changelog-${release.version}`)}</guid>`,
    `      <pubDate>${pubDate}</pubDate>`,
    `      <description><![CDATA[${html}]]></description>`,
    "    </item>",
  ].join("\n");
});

const lastBuildDate = new Date(`${releases[0].date}T00:00:00Z`).toUTCString();
const feed = [
  '<?xml version="1.0" encoding="UTF-8"?>',
  '<rss version="2.0" xmlns:atom="http://www.w3.org/2005/Atom">',
  "  <channel>",
  `    <title>${escapeXml(`${site.name} changelog`)}</title>`,
  `    <link>${escapeXml(changelogUrl)}</link>`,
  `    <atom:link href="${escapeXml(feedUrl)}" rel="self" type="application/rss+xml"/>`,
  `    <description>${escapeXml(
    `Notable changes to ${site.name}, newest first.`
  )}</description>`,
  "    <language>en</language>",
  `    <lastBuildDate>${lastBuildDate}</lastBuildDate>`,
  ...items,
  "  </channel>",
  "</rss>",
  "",
].join("\n");

fs.mkdirSync(path.dirname(outputFile), { recursive: true });
fs.writeFileSync(outputFile, feed, "utf8");

console.log(
  `build-rss: ${releases.length} release(s) (${releases[0].version} … ${
    releases[releases.length - 1].version
  }) -> public/changelog.xml`
);
