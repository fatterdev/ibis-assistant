import { defineConfig } from "astro/config";
import starlight from "@astrojs/starlight";
import sitemap from "@astrojs/sitemap";
import { enabledLocales } from "./src/data/i18n.mjs";
import { sidebar } from "./src/data/manifest.mjs";
import { ogUrlFor } from "./src/data/og.mjs";
import { basePath, site, siteUrl, social } from "./src/data/site.mjs";
import { socialHead } from "./src/data/structured-data.mjs";

const rootPath = basePath === "/" ? "/" : `${basePath}/`;

// A locale is configured only when site/translations/<locale>/ carries at least
// one real translation. With no translations the config is exactly the
// English-only site: no /it/ routes and no language selector.
const locales = enabledLocales();
const localeConfig =
  locales.length > 0
    ? {
        defaultLocale: "root",
        locales: {
          root: { label: "English", lang: "en" },
          ...Object.fromEntries(
            locales.map((locale) => [
              locale.code,
              { label: locale.label, lang: locale.lang },
            ])
          ),
        },
      }
    : {};

// The locale root is a redirect page, not a content page: keep it out of the
// sitemap (and /404/ is already excluded).
const localeRoots = new Set(locales.map((locale) => `${siteUrl}${rootPath}${locale.code}`));

// Defaults for every page (the landing and product pages override og:image and
// add their own JSON-LD through frontmatter head entries).
const head = [
  {
    tag: "link",
    attrs: {
      rel: "alternate",
      type: "application/rss+xml",
      title: `${site.name} changelog`,
      href: `${rootPath}changelog.xml`,
    },
  },
  ...socialHead({
    imageUrl: new URL(ogUrlFor(""), `${siteUrl}/`).href,
    title: site.title,
    description: site.description,
  }),
];

export default defineConfig({
  site: siteUrl,
  base: basePath,
  trailingSlash: "always",
  integrations: [
    starlight({
      ...localeConfig,
      title: site.title,
      description: site.description,
      social,
      sidebar,
      head,
      customCss: ["./src/styles/custom.css"],
      lastUpdated: false,
      pagination: true,
      pagefind: true,
      credits: false,
      disable404Route: true,
      components: {
        PageTitle: "./src/components/PageTitle.astro",
        LanguageSelect: "./src/components/LanguageSelect.astro",
      },
      tableOfContents: { minHeadingLevel: 2, maxHeadingLevel: 3 },
      markdown: { headingLinks: true },
    }),
    sitemap({
      filter: (page) =>
        !/\/404\/?$/.test(page) && !localeRoots.has(page.replace(/\/$/, "")),
    }),
  ],
});
