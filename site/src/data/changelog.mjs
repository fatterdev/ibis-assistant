// CHANGELOG.md (Keep a Changelog) -> a small, deterministic HTML view for the
// site. The RSS feed parses the same file independently; this module is only
// for the /changelog/ page.
import { readRepoFile } from "./repo.mjs";

function escapeHtml(value) {
  return String(value)
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

export function renderInline(text) {
  return escapeHtml(text)
    .replace(/`([^`]+)`/g, "<code>$1</code>")
    .replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>")
    .replace(/\*([^*]+)\*/g, "<em>$1</em>");
}

function renderBody(lines) {
  const out = [];
  let list = [];
  let paragraph = [];

  const flushParagraph = () => {
    if (paragraph.length > 0) {
      out.push(`<p>${renderInline(paragraph.join(" "))}</p>`);
      paragraph = [];
    }
  };
  const flushList = () => {
    if (list.length > 0) {
      out.push(`<ul>${list.map((item) => `<li>${renderInline(item)}</li>`).join("")}</ul>`);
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
      out.push(`<h3>${renderInline(line.slice(4))}</h3>`);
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

export function parseChangelog() {
  const markdown = readRepoFile("CHANGELOG.md");
  const lines = markdown.split("\n");
  const releases = [];
  let current = null;

  for (const line of lines) {
    const heading = line.match(/^##\s+\[([^\]]+)\]\s*(?:-\s*(\d{4}-\d{2}-\d{2}))?\s*$/);
    if (heading) {
      const [, version, date] = heading;
      current = {
        version,
        date,
        released: Boolean(date) && version.toLowerCase() !== "unreleased",
        body: [],
      };
      releases.push(current);
      continue;
    }
    if (current) current.body.push(line);
  }

  return releases.map((release) => ({
    ...release,
    html: renderBody(release.body),
  }));
}
