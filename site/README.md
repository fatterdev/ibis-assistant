# Ibis Assistant site

The public product site and documentation for Ibis Assistant: Astro + Starlight,
static output, built for GitHub Pages from the public repository.

`docs/` is the only content source for the docs collection. The site is a build
artifact: generated content, copied assets, OG images, the feed and `llms.txt`
are gitignored and rebuilt on every build. English is the default locale at the
site root; a real translation is a hand-written file under
`site/translations/` and a locale exists only while it has one.

## Requirements

- Node.js **24.14 or newer** (the CI pin).
- npm (the lockfile is committed; use `npm ci` in CI).

## Build and preview

```sh
cd site
npm ci
npm run build      # i18n + content gates -> sync -> og -> rss -> llms -> astro -> domain -> versions
npm run preview    # serves dist/ at http://localhost:4321/ibis-assistant/
```

`npm run build` runs, in order:

1. `check:i18n` - validates `site/translations/` (locale codes, manifest slugs,
   an H1 and a real translated body, no frontmatter, no copy of the English
   source). Reports English-only when the directory has no translation files.
2. `check:content` - validates `src/data/manifest.mjs`, the private deny list,
   unique slugs/sources and the `public-paths.txt` allowlist (including the
   `site` entry).
3. `sync:assets` - copies the logo and the committed screenshots from
   `docs/assets/` and `site/assets/shots/` into the generated `src/assets/`.
4. `sync:docs` - regenerates `src/content/docs/` from the manifest: frontmatter,
   title from the first H1 when needed, link rewriting, per-page OG/Twitter meta
   and `TechArticle` JSON-LD, copied public files. Private links are flattened
   to their labels (the prose stays; no private path ships).
5. `build:og` - 1200x630 PNG Open Graph images for every route from sharp + an
   SVG template, with the real Ibis mark composited on top.
6. `build:rss` - `public/changelog.xml` from `CHANGELOG.md` (Keep a Changelog;
   "Unreleased" excluded, dates from the release headings).
7. `build:llms` - `public/llms.txt` (annotated route index) and
   `public/llms-full.txt` (concatenated Markdown) from the manifest.
8. `astro build` - landing, product pages, docs, license, 404, robots.txt,
   sitemap and Pagefind.
9. `build:domain` - optional custom domain: validates `CNAME` against
   `SITE_URL`/`BASE_PATH` and writes `dist/CNAME`. Without a domain it reports
   the project-Pages default and does nothing.
10. `build:versions` - writes the `/latest/` redirect and `dist/versions.json`.
    The site is latest-only until v1, so no `/v1/` tree is published.

For development:

```sh
npm run dev        # sync + og + rss + llms + astro dev
```

## Routes and content

`src/data/manifest.mjs` is the single source of truth for docs routes and the
sidebar. Add a public Markdown document there (with a unique `slug` and an
`order`) and it is generated, linked and gated. A document that is not in the
manifest is not a page.

- `source` is relative to the repository root.
- `slug` becomes the route and the generated file name.
- `title` is the page/sidebar label; `order` controls the sidebar.
- Every source must exist, be public (deny list, plus the allowlist when
  `public-paths.txt` exists) and be covered by `public-paths.txt`.

Links are rewritten by `scripts/rewrite-links.mjs`: manifest docs become site
routes, other public files are copied to `public/files/`, external links are
left alone, private links are flattened to their label, and anything
unresolvable fails the build with the file and link. `LICENSE`/`NOTICE` links
map to `/license/`, which renders both files.

Product pages live in `src/pages` and are not in the docs collection: the
landing, `quickstart`, `connect`, the `features/*` tour, `team-server`,
`security`, `changelog`, `roadmap`, `about`, `license` and `404`. They use the
shared `ProductPage` layout (Starlight page shell, product nav, next-step
footer) and the `StepRail`, `FeatureCard`, `CodeBlock`, `Callout`,
`Screenshot` and `ComparisonTable` components.

## Screenshots

The screenshots in `site/assets/shots/` are committed and refreshed with:

```sh
npm run shots
```

The script renders the real Activity/Operations/Runtime webview bundle
(`vscode-extension/media/activity.css` + `activity.js`) in Chrome through
Playwright with a curated state, and captures the Settings tabs from a running
daemon (`http://127.0.0.1:3030/settings/`). The webview is the real UI code;
the state is sample data. Refresh the shots when the UI changes, before a
release.

## Gates

```sh
npm run check:i18n       # translations: locale codes, slugs, H1/body, no copies
npm run check:content    # manifest + allowlist + deny list
npm run check:links      # internal links and #anchors over dist/
npm run check:private    # private paths/links/content in dist/
npm run test:a11y        # Playwright + axe on the landing, product pages, docs, license
npm run test:budget      # HTML/JS byte budget against the recorded baseline
```

`test:a11y` uses an installed Chrome/Edge through `playwright-core`; set
`A11Y_CHANNEL` or `A11Y_EXECUTABLE` to override the browser.

### Private content

The content gate rejects private sources and any link to a private path.
`check:private` scans `dist/` for:

- private files and directories (the deny list, `docs/planning/`,
  `docs/superpowers/`, `.ibis/`, `.cursor/`, `target/`, `dist/`, `artifacts/`);
- `href`/`src`/`action`/`poster`/`url(...)` targets that resolve to a private
  path, including GitHub `blob/main/docs/...` links;
- the bodies of `public-paths.txt` and the private repository policy (so a
  renamed copy is still caught).

## URL and base path

The default deployment is a GitHub project page:

```sh
SITE_URL=https://fatterdev.github.io BASE_PATH=/ibis-assistant npm run build
```

The defaults in `src/data/site.mjs` are exactly those values. For a custom
domain use `SITE_URL=https://example.org BASE_PATH=/`. Internal links are
prefixed with the base path at sync time, so test both values before shipping:

```powershell
$env:BASE_PATH="/"; $env:SITE_URL="http://localhost:4321"; npm run build
```

### Custom domain

A custom domain is configuration, never a committed default. The repository
does not choose a domain. Set all three values consistently:

```sh
SITE_URL=https://example.org BASE_PATH=/ CNAME=example.org npm run build
```

`build:domain` writes `dist/CNAME` and validates that `CNAME` is a bare host
name, `BASE_PATH` is `/`, and `SITE_URL` matches the CNAME (a `www.` prefix on
either side is accepted). It fails with the corrected command on a mismatch.
In GitHub Actions set the repository variables `SITE_URL`, `BASE_PATH` and
`CNAME`; `site.yml` passes `vars.CNAME` through.

## Deployment

`.github/workflows/site.yml` builds the site and runs every gate on pushes,
pull requests, the weekly schedule and manual dispatch. On `main` (and
`workflow_dispatch`) the `deploy` job publishes `site/dist` with
`actions/deploy-pages@v4` to the `github-pages` environment.

### Activating Pages

1. Make the repository public. GitHub Pages on a private repository requires a
   paid plan; until then the deploy job is correct but inert.
2. Settings -> Pages -> Source: **GitHub Actions**. The workflow does not enable
   Pages itself.
3. Set the repository variable `PAGES_ENABLED=true` (Settings -> Secrets and
   variables -> Actions -> Variables). Until it is set, the `deploy` job is
   skipped and the build stays green.
4. Push to `main` (or run the Site workflow manually). The `build` job runs the
   full gate suite; the `deploy` job publishes the artifact.
5. Optional custom domain: set the repository variables `SITE_URL`,
   `BASE_PATH=/` and `CNAME`, configure DNS, enable Enforce HTTPS. The next
   deploy writes `dist/CNAME`.

The first deploy is the project page
`https://fatterdev.github.io/ibis-assistant/` until a domain is configured.

## Constraints

- No runtime network: no CDN, remote fonts/images/scripts, analytics or server.
- No machine translation and no fake locale: a locale exists only with a real
  translation file, and `check:i18n` rejects an English body under another
  locale.
- No committed generated content: `src/content/docs/`, `src/assets/`,
  `public/favicon.svg`, `public/files/`, `public/og/`, `public/changelog.xml`,
  `public/llms.txt`, `public/llms-full.txt`, `.cache/` and `dist/` are
  gitignored.
- Do not edit `docs/` to add site frontmatter or fix links; the sync does it.
