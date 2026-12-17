// Optional custom domain for GitHub Pages.
//
// The default deployment is the project page
// https://fatterdev.github.io/ibis-assistant/ and needs no CNAME. A custom
// domain is configuration, never a committed default:
//
//   SITE_URL=https://example.org BASE_PATH=/ CNAME=example.org npm run build
//
// `CNAME` (or a committed site/public/CNAME, which Astro copies) must match
// SITE_URL and require BASE_PATH=/. The script writes dist/CNAME only after
// the build; without a domain it reports the project-Pages default and does
// nothing. The repository does not choose or commit a real domain.
import fs from "node:fs";
import path from "node:path";
import url from "node:url";
import { basePath, siteUrl } from "../src/data/site.mjs";

const here = path.dirname(url.fileURLToPath(import.meta.url));
const siteRoot = path.resolve(here, "..");
const distRoot = path.join(siteRoot, "dist");
const committedFile = path.join(siteRoot, "public", "CNAME");

function fail(message) {
  console.error(`write-cname: ${message}`);
  process.exit(1);
}

if (process.env.SITE_SNAPSHOT) {
  console.log(`write-cname: skipped (building snapshot ${process.env.SITE_SNAPSHOT})`);
  process.exit(0);
}

const envCname = (process.env.CNAME ?? "").trim();
const committedCname = fs.existsSync(committedFile)
  ? fs.readFileSync(committedFile, "utf8").trim()
  : "";

if (envCname && committedCname && envCname !== committedCname) {
  fail(
    `CNAME=${envCname} conflicts with site/public/CNAME=${committedCname}; ` +
      "keep one source of truth"
  );
}

const cname = envCname || committedCname;
if (!cname) {
  console.log("write-cname: no custom domain (project Pages default)");
  process.exit(0);
}

if (!/^(?!-)[a-z0-9-]+(?:\.[a-z0-9-]+)+$/i.test(cname)) {
  fail(`CNAME must be a bare host name such as example.org (got ${JSON.stringify(cname)})`);
}
if (basePath !== "/") {
  fail(
    `CNAME=${cname} requires BASE_PATH=/ (the build currently uses ${basePath}); ` +
      `run SITE_URL=https://${cname} BASE_PATH=/ CNAME=${cname} npm run build`
  );
}

const parsedSiteUrl = new URL(siteUrl);
if (parsedSiteUrl.pathname !== "/" || parsedSiteUrl.search || parsedSiteUrl.hash) {
  fail(`SITE_URL must be an origin such as https://${cname} (got ${siteUrl})`);
}
const host = parsedSiteUrl.host.toLowerCase();
const normalized = cname.toLowerCase();
const matches = host === normalized || host === `www.${normalized}` || `www.${host}` === normalized;
if (!matches) {
  fail(
    `SITE_URL host ${host} does not match CNAME ${normalized}; ` +
      `set SITE_URL=https://${normalized} (or the matching www host)`
  );
}

if (!fs.existsSync(distRoot)) fail("site/dist does not exist; run `npm run build` first");

fs.writeFileSync(path.join(distRoot, "CNAME"), `${cname}\n`, "utf8");
console.log(`write-cname: ${cname} -> dist/CNAME`);
