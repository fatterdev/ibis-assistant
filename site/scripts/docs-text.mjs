// Shared Markdown text helpers for the site build: the first H1 and the first
// paragraph after it. sync-docs uses them to write the Starlight frontmatter,
// build-llms uses the same extraction for the llms.txt summaries - one rule set,
// no second parser drifting from the pages.

/** Find the first H1 outside a fenced code block. */
export function findH1(lines) {
  let fence = null;
  for (let index = 0; index < lines.length; index += 1) {
    const line = lines[index];
    const fenceMatch = line.match(/^\s{0,3}(`{3,}|~{3,})/);
    if (fenceMatch) {
      if (!fence) fence = fenceMatch[1][0];
      else if (fenceMatch[1][0] === fence) fence = null;
      continue;
    }
    if (fence) continue;
    const match = line.match(/^#\s+(.+?)\s*$/);
    if (match) return { index, title: match[1] };
  }
  return null;
}

/** Strip the inline Markdown that would otherwise leak into a meta description. */
export function stripInlineMarkdown(value) {
  return value
    .replace(/!\[([^\]]*)\]\([^)]*\)/g, "$1")
    .replace(/\[([^\]]+)\]\([^)]*\)/g, "$1")
    .replace(/`([^`]*)`/g, "$1")
    .replace(/\*\*([^*]+)\*\*/g, "$1")
    .replace(/\*([^*]+)\*/g, "$1")
    .replace(/__([^_]+)__/g, "$1")
    .replace(/_([^_]+)_/g, "$1")
    .replace(/<[^>]+>/g, "")
    .replace(/\s+/g, " ")
    .trim();
}

/** First paragraph after the H1, stripped to plain text; `limit` 0 keeps it whole. */
export function findDescription(lines, h1Index, limit = 160) {
  for (let index = h1Index + 1; index < lines.length; index += 1) {
    const line = lines[index].trim();
    if (!line) continue;
    if (line.startsWith("#")) break;
    if (line.startsWith("|")) break;
    if (line.startsWith("```") || line.startsWith("~~~")) break;
    if (line.startsWith("- ") || line.startsWith("* ") || line.startsWith("+ ")) break;
    // Blockquotes are status/disclaimer banners, not page descriptions.
    if (line.startsWith(">")) continue;

    const parts = [line];
    for (let next = index + 1; next < lines.length; next += 1) {
      const candidate = lines[next].trim();
      if (!candidate || candidate.startsWith("#") || candidate.startsWith("|")) break;
      if (candidate.startsWith("```") || candidate.startsWith("~~~")) break;
      if (candidate.startsWith(">")) break;
      parts.push(candidate);
    }
    const text = stripInlineMarkdown(parts.join(" "));
    if (!text) return "";
    if (limit === 0 || text.length <= limit) return text;
    return `${text.slice(0, limit - 3).trimEnd()}...`;
  }
  return "";
}
