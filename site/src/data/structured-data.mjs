// JSON-LD structured data, generated at build time and emitted in the page
// head (Starlight's `head` frontmatter renders a script tag with raw content).
// Everything here comes from src/data/site.mjs and the manifest - no invented
// claims, no dates.
import { basePath, site, siteUrl } from "./site.mjs";

const siteRoot = `${siteUrl}${basePath === "/" ? "/" : `${basePath}/`}`;
const licenseUrl = "https://www.apache.org/licenses/LICENSE-2.0";

/** `SoftwareApplication` for the landing page. */
export function softwareApplicationLd() {
  return {
    "@context": "https://schema.org",
    "@type": "SoftwareApplication",
    name: site.name,
    applicationCategory: "DeveloperApplication",
    applicationSubCategory: "Project memory and code intelligence",
    operatingSystem: "Windows, Linux, macOS (via MCP)",
    description: site.description,
    url: siteRoot,
    codeRepository: site.repo,
    license: licenseUrl,
    isAccessibleForFree: true,
    offers: { "@type": "Offer", price: "0", priceCurrency: "USD" },
    author: { "@type": "Organization", name: "fatterdev", url: site.repo },
    programmingLanguage: ["Rust", "TypeScript", "JavaScript"],
  };
}

/** `TechArticle` for one documentation page (optionally a translated one). */
export function techArticleLd({ title, description, slug, locale }) {
  const route = slug.replace(/^\/+|\/+$/g, "");
  const localizedRoute = locale ? `${locale}/${route}` : route;
  const url = localizedRoute ? new URL(`${localizedRoute}/`, siteRoot).href : siteRoot;
  return {
    "@context": "https://schema.org",
    "@type": "TechArticle",
    headline: title,
    description: description || site.description,
    url,
    mainEntityOfPage: { "@type": "WebPage", "@id": url },
    isPartOf: { "@type": "WebSite", name: site.title, url: siteRoot },
    inLanguage: locale ?? "en",
    author: { "@type": "Organization", name: "fatterdev", url: site.repo },
    license: licenseUrl,
  };
}

/** Head entries (Starlight HeadConfig[]) for a JSON-LD payload. */
export function jsonLdHead(data) {
  return [{ tag: "script", attrs: { type: "application/ld+json" }, content: JSON.stringify(data) }];
}

/** Head entries for the OG/Twitter image of a page. */
export function socialHead({ imageUrl, title, description }) {
  const head = [
    { tag: "meta", attrs: { property: "og:image", content: imageUrl } },
    { tag: "meta", attrs: { property: "og:image:width", content: "1200" } },
    { tag: "meta", attrs: { property: "og:image:height", content: "630" } },
    { tag: "meta", attrs: { property: "og:image:alt", content: title } },
    { tag: "meta", attrs: { name: "twitter:image", content: imageUrl } },
  ];
  if (description) head.push({ tag: "meta", attrs: { name: "twitter:description", content: description } });
  return head;
}
