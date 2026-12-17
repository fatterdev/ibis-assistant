// The single source of truth for the public site: every entry below produces
// one docs route, one sidebar entry and one allowlist check.
//
// Rules:
// - `source` is relative to the repository root (no `..`, no absolute paths).
// - `slug` is unique and becomes both `src/content/docs/<slug>.md` and the route.
// - `title` is the page/sidebar label; `order` controls the sidebar order.
// - A source must exist, must not match the private deny list and must be
//   covered by public-paths.txt. `scripts/check-content.mjs` enforces all four.
//
// Only documents listed here are published. Generated surfaces that are not
// Markdown docs (landing, product pages, 404, license) live in src/pages.
import { enabledLocales, translationFor, translationTitle } from "./i18n.mjs";

export const sections = [
  {
    id: "start",
    label: "Documentation",
    items: [
      {
        source: "site/content/docs-index.md",
        slug: "docs",
        title: "Documentation",
        order: 0,
      },
    ],
  },
  {
    id: "guides",
    label: "Guides",
    items: [
      { source: "docs/memory_layer.md", slug: "docs/memory", title: "Typed memory", order: 10 },
      { source: "docs/log_analysis_pipeline.md", slug: "docs/logs", title: "Log analysis", order: 20 },
      { source: "docs/log_ingestion.md", slug: "docs/log-ingestion", title: "Log ingestion", order: 30 },
      { source: "docs/TICKETING_CLIENT.md", slug: "docs/tickets", title: "Tickets and PRs", order: 40 },
      { source: "docs/ide-integrations.md", slug: "docs/ide-integrations", title: "IDE integrations", order: 50 },
      { source: "docs/runtime_modes.md", slug: "docs/runtime-modes", title: "Runtime modes", order: 60 },
      { source: "docs/team_server.md", slug: "docs/team-server", title: "Team server", order: 70 },
      { source: "docs/ai_and_settings.md", slug: "docs/settings", title: "AI and settings", order: 80 },
      { source: "docs/opencode_integration.md", slug: "docs/opencode", title: "OpenCode", order: 90 },
      { source: "docs/CLAUDE_INTEGRATION.md", slug: "docs/claude", title: "Claude Desktop", order: 100 },
      { source: "docs/ide_host_and_lm_bridge.md", slug: "docs/ide-host", title: "IDE host and LM bridge", order: 110 },
    ],
  },
  {
    id: "reference",
    label: "Reference",
    items: [
      { source: "docs/naming.md", slug: "docs/naming", title: "Naming", order: 10 },
      { source: "docs/identity_and_scope.md", slug: "docs/identity", title: "Project identity", order: 20 },
      { source: "docs/decision_engine.md", slug: "docs/decision-engine", title: "Decision engine", order: 30 },
      { source: "docs/code_ingest_polyglot_and_rules.md", slug: "docs/code-ingest", title: "Code ingest", order: 40 },
      { source: "docs/commit_meaning_temporal.md", slug: "docs/commit-meaning", title: "Commit meaning", order: 50 },
      { source: "docs/competitive_memory_landscape.md", slug: "docs/competitive-landscape", title: "Competitive landscape", order: 60 },
      { source: "docs/shared_topology.md", slug: "docs/shared-topology", title: "Shared topology", order: 70 },
      { source: "docs/nightly_live_eval.md", slug: "docs/nightly-eval", title: "Nightly live eval", order: 80 },
    ],
  },
];

/** Every manifest item, in sidebar order. */
export const items = sections.flatMap((section) =>
  [...section.items]
    .sort((a, b) => a.order - b.order)
    .map((item) => ({ ...item, section: section.id }))
);

/**
 * Sidebar label translations for one item, keyed by locale code. Starlight
 * resolves `translations` by the locale's `lang`, which i18n.mjs sets to the
 * code. A missing translation keeps the English label.
 */
function labelTranslations(item) {
  const translations = {};
  for (const locale of enabledLocales()) {
    const entry = translationFor(locale.code, item.slug);
    const title = entry ? translationTitle(entry) : null;
    if (title) translations[locale.code] = title;
  }
  return Object.keys(translations).length > 0 ? translations : undefined;
}

/** Starlight sidebar configuration, derived from the manifest. */
export const sidebar = [
  {
    label: "Product",
    items: [
      { label: "Product site", link: "/" },
      { label: "Feature tour", link: "/features/" },
      { label: "Quickstart", link: "/quickstart/" },
      { label: "Connect", link: "/connect/" },
      { label: "Team server", link: "/team-server/" },
    ],
  },
  ...sections.map((section) => ({
    label: section.label,
    items: [...section.items]
      .sort((a, b) => a.order - b.order)
      .map((item) => {
        const translations = labelTranslations(item);
        return {
          label: item.title ?? item.slug,
          slug: item.slug,
          ...(translations ? { translations } : {}),
        };
      }),
  })),
];

/** Lookup helpers used by the content scripts. */
export const itemBySource = new Map(items.map((item) => [item.source, item]));
export const itemBySlug = new Map(items.map((item) => [item.slug, item]));
