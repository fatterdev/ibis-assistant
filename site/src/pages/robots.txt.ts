import type { APIRoute } from "astro";
import { basePath, siteUrl } from "../data/site.mjs";

export const GET: APIRoute = () => {
  const base = basePath === "/" ? "/" : `${basePath}/`;
  const sitemap = new URL(`${base}sitemap-index.xml`, `${siteUrl}/`).href;
  const body = [
    "User-agent: *",
    "Allow: /",
    "",
    `Sitemap: ${sitemap}`,
    "",
  ].join("\n");

  return new Response(body, {
    headers: { "Content-Type": "text/plain; charset=utf-8" },
  });
};
