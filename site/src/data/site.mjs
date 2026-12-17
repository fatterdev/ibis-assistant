// Site identity and the single place where the public URL and base path live.
// Build-time environment overrides (used by CI and the local base-path check):
//   SITE_URL   origin only, e.g. https://fatterdev.github.io
//   BASE_PATH  /ibis-assistant (project Pages) or / (custom domain)
const rawSiteUrl = process.env.SITE_URL ?? "https://fatterdev.github.io";
const rawBasePath = process.env.BASE_PATH ?? "/ibis-assistant";

export const siteUrl = rawSiteUrl.replace(/\/+$/, "");

export const basePath =
  rawBasePath === "/" ? "/" : `/${rawBasePath.replace(/^\/+|\/+$/g, "")}`;

export const site = {
  name: "Ibis Assistant",
  title: "Ibis Assistant",
  description:
    "Living project memory for real codebases: one binary that turns git history, AST structure, logs, and tickets into a queryable knowledge graph over MCP.",
  url: siteUrl,
  base: basePath,
  repo: "https://github.com/fatterdev/ibis-assistant",
  issues: "https://github.com/fatterdev/ibis-assistant/issues",
  releases: "https://github.com/fatterdev/ibis-assistant/releases",
  marketplace:
    "https://marketplace.visualstudio.com/items?itemName=fatterdev.ibis-assistant",
  docs: "https://github.com/fatterdev/ibis-assistant/tree/main/docs",
  license: "Apache-2.0",
  licenseUrl: "https://github.com/fatterdev/ibis-assistant/blob/main/LICENSE",
  noticeUrl: "https://github.com/fatterdev/ibis-assistant/blob/main/NOTICE",
};

export const social = [
  { icon: "github", label: "GitHub", href: site.repo },
];

/** Prefix a root-relative path with the configured base path. */
export function withBase(path = "/") {
  const normalized = path.startsWith("/") ? path : `/${path}`;
  return basePath === "/" ? normalized : `${basePath}${normalized}`;
}
