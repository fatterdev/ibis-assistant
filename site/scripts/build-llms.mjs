// llms.txt + llms-full.txt from the manifest (llmstxt.org conventions).
// docs/ stays the only source: the short file is the annotated route index, the
// full file is the concatenated Markdown. Deterministic: no dates, no build id.
import fs from "node:fs";
import path from "node:path";
import url from "node:url";
import { items, sections } from "../src/data/manifest.mjs";
import { basePath, site, siteUrl } from "../src/data/site.mjs";
import { findDescription, findH1 } from "./docs-text.mjs";

const here = path.dirname(url.fileURLToPath(import.meta.url));
const siteRoot = path.resolve(here, "..");
const repoRoot = path.resolve(siteRoot, "..");
const publicRoot = path.join(siteRoot, "public");

const siteRootUrl = `${siteUrl}${basePath === "/" ? "/" : `${basePath}/`}`;
const routeUrl = (slug) => new URL(`${slug.replace(/^\/+|\/+$/g, "")}/`, siteRootUrl).href;

function read(relative) {
  return fs
    .readFileSync(path.join(repoRoot, relative), "utf8")
    .replace(/\r\n?/g, "\n");
}

const pages = items.map((item) => {
  const markdown = read(item.source);
  const lines = markdown.split("\n");
  const h1 = findH1(lines);
  const title = item.title ?? h1?.title ?? item.slug;
  const description = h1 ? findDescription(lines, h1.index, 0) : "";
  return { ...item, markdown, lines, h1, title, description, url: routeUrl(item.slug) };
});

const sectionLabel = new Map(sections.map((section) => [section.id, section.label]));

const productRoutes = [
  ["Home", ""],
  ["Quickstart", "quickstart"],
  ["Connect", "connect"],
  ["Feature tour", "features"],
  ["Typed memory", "features/memory"],
  ["Forensics", "features/forensics"],
  ["Log analysis", "features/logs"],
  ["Tickets and PRs", "features/tickets"],
  ["Activity and operations", "features/activity"],
  ["Command line", "features/cli"],
  ["Team server", "team-server"],
  ["Security", "security"],
  ["Changelog", "changelog"],
  ["Roadmap", "roadmap"],
  ["About", "about"],
  ["License", "license"],
];

// Short index: product routes first, then one section per manifest section.
const short = [
  `# ${site.name}`,
  "",
  `> ${site.description}`,
  "",
  `${site.name} is an open-source, local-first MCP server for project memory. ` +
    `It ingests git causality, polyglot AST chunks, logs, and tickets into one ` +
    `SurrealDB graph and keeps typed team memory on that same graph. Licensed ` +
    `${site.license}.`,
  "",
  "## Product",
  "",
];

for (const [label, route] of productRoutes) {
  short.push(`- [${label}](${new URL(route ? `${route}/` : "", siteRootUrl).href})`);
}
short.push("");

for (const section of sections) {
  const entries = pages.filter((page) => page.section === section.id);
  if (entries.length === 0) continue;
  short.push(`## ${section.label}`, "");
  for (const page of entries) {
    const note = page.description ? `: ${page.description}` : "";
    short.push(`- [${page.title}](${page.url})${note}`);
  }
  short.push("");
}

short.push("## Optional", "");
short.push(`- [Full documentation](${new URL("llms-full.txt", siteRootUrl).href}): every documentation page above, concatenated as Markdown`);
short.push(`- [Changelog feed](${new URL("changelog.xml", siteRootUrl).href}): RSS releases`);
short.push(`- [Source repository](${site.repo})`);
short.push("");

// Full file: header + every documentation page body with its canonical URL.
const full = [
  `# ${site.name}`,
  "",
  `> ${site.description}`,
  "",
  `Canonical site: ${siteRootUrl}`,
  `Repository: ${site.repo}`,
  `License: ${site.license} (see ${new URL("license/", siteRootUrl).href})`,
  "",
  "## Product summary",
  "",
  `${site.name} is an open-source, local-first MCP server for project memory. ` +
    `It ingests git causality, polyglot AST chunks, logs, and tickets into one ` +
    `SurrealDB graph and keeps typed team memory on that same graph. It runs as ` +
    `a personal daemon, an IDE plugin child, or a shared team server.`,
  "",
];

for (const section of sections) {
  const entries = pages.filter((page) => page.section === section.id);
  if (entries.length === 0) continue;
  full.push(`# ${sectionLabel.get(section.id) ?? section.id}`, "");
  for (const page of entries) {
    const body = page.h1
      ? [...page.lines.slice(0, page.h1.index), ...page.lines.slice(page.h1.index + 1)].join("\n")
      : page.markdown;
    full.push("---", "", `<!-- ${page.url} -->`, "", body.trim(), "");
  }
}

fs.mkdirSync(publicRoot, { recursive: true });
fs.writeFileSync(path.join(publicRoot, "llms.txt"), `${short.join("\n").trimEnd()}\n`, "utf8");
fs.writeFileSync(path.join(publicRoot, "llms-full.txt"), `${full.join("\n").trimEnd()}\n`, "utf8");

const shortBytes = Buffer.byteLength(fs.readFileSync(path.join(publicRoot, "llms.txt")));
const fullBytes = Buffer.byteLength(fs.readFileSync(path.join(publicRoot, "llms-full.txt")));
console.log(
  `build-llms: llms.txt (${shortBytes} B, ${pages.length} route(s)) + llms-full.txt (${fullBytes} B)`
);
