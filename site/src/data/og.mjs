// OG image naming shared by the generator (scripts/build-og.mjs), the docs
// sync (per-page meta tags) and the Astro pages. One convention: the slug with
// its slashes flattened, so `/docs/memory/` -> `docs-memory.png`. A translated
// page gets its own card: `docs-memory-it.png`.
import { withBase } from "./site.mjs";

/** File name (inside public/og/) for a route slug; "" is the landing page. */
export function ogFileFor(slug, locale) {
  const base = slug === "" ? "home" : slug.replace(/^\/+|\/+$/g, "").replace(/\//g, "-");
  return locale ? `${base}-${locale}.png` : `${base}.png`;
}

/** Public URL of the OG image for a route slug and optional locale. */
export function ogUrlFor(slug, locale) {
  return withBase(`/og/${ogFileFor(slug, locale)}`);
}

/** The OG image dimensions the generator always uses (og:image:width/height). */
export const OG_SIZE = { width: 1200, height: 630 };
