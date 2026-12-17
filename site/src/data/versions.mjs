// The product version shown by the site. The runtime version in Cargo.toml is
// the product version; the VSIX has its own version and is not used here.
import { readRepoFile } from "./repo.mjs";

const cargo = readRepoFile("Cargo.toml");
const match = cargo.match(/^\s*version\s*=\s*"([^"]+)"/m);
export const currentVersion = match ? match[1] : "0.0.0";

/** The stable alias for the current docs; snapshots are added after v1. */
export const latestAlias = "latest";

/**
 * Version snapshots are prebuilt artifacts under site/.cache/versions/<id>/.
 * The site is latest-only until v1, so this list is empty and no /v1/ tree is
 * published. Add `{ id: "v1", version: "1.0.0" }` when the snapshot exists.
 */
export const snapshots = [];
