# Settings SPA headless smoke (WQ-8 R8)

Real-browser smoke for the embedded settings SPA. It complements the
deterministic, browser-free gate in
`crates/ibis-settings/tests/spa_onboarding.rs`: that test proves the assets and
API contract, this harness proves the page actually boots, renders every
screen, and stays free of uncaught console errors in Chrome.

The harness uses only Node built-ins (global `WebSocket` + `fetch`) and the
Chrome DevTools Protocol. It never downloads a browser and only talks to the
loopback settings server.

## Prerequisites

- Node >= 22 (the harness uses the built-in `WebSocket`).
- Chrome or Chromium. Set `CHROME_PATH` if it is not in a standard location.
- A Rust toolchain for the smoke server.

## Local run

Terminal 1 — serve the real SPA + settings API on an ephemeral loopback port:

```bash
export RUSTC_WRAPPER=""
export IBIS_SETTINGS_SPA_URL_FILE="$PWD/artifacts/settings-spa-smoke/url.txt"
mkdir -p artifacts/settings-spa-smoke
rm -f "$IBIS_SETTINGS_SPA_URL_FILE"
cargo test -p ibis-settings --test spa_browser_smoke -- \
  --ignored --nocapture serve_spa_for_browser_smoke
```

PowerShell equivalent:

```powershell
$env:RUSTC_WRAPPER = ""
$env:IBIS_SETTINGS_SPA_URL_FILE = Join-Path $env:TEMP "ibis-settings-spa-smoke-url.txt"
Remove-Item $env:IBIS_SETTINGS_SPA_URL_FILE -ErrorAction SilentlyContinue
cargo test -p ibis-settings --test spa_browser_smoke -- --ignored --nocapture serve_spa_for_browser_smoke
```

The server prints `IBIS_SETTINGS_SPA_URL=http://127.0.0.1:<port>/settings/`
and writes the same URL to `IBIS_SETTINGS_SPA_URL_FILE`.

Terminal 2 — drive headless Chrome and assert the page:

```bash
node scripts/settings-spa-smoke.mjs \
  --url "$(cat artifacts/settings-spa-smoke/url.txt)" \
  --artifacts-dir artifacts/settings-spa-smoke
```

```powershell
node scripts/settings-spa-smoke.mjs `
  --url (Get-Content (Join-Path $env:TEMP "ibis-settings-spa-smoke-url.txt")) `
  --artifacts-dir artifacts/settings-spa-smoke
```

A successful run prints `SPA_SMOKE_OK <url>` and exits 0. Any assertion or
console failure prints `SPA_SMOKE_FAILED` and exits 1.

## Options and environment

| Option | Environment | Meaning |
|---|---|---|
| `--url` | `IBIS_SETTINGS_SPA_URL` | Settings SPA URL (required) |
| `--chrome` | `CHROME_PATH` | Chrome/Chromium binary; otherwise standard platform paths are probed |
| `--artifacts-dir` | — | Output directory (default `artifacts/settings-spa-smoke`) |
| `--timeout-ms` | — | Per-wait budget (default 30000) |

The harness writes `result.json` and `console.txt` (and, once the page has
loaded, `dom.html` and `screenshot.png`) to the artifacts directory.
`artifacts/` is git-ignored.

## What it asserts

- The page title and the embedded `style.css` load.
- The tab bar contains **Onboarding, Providers, Agents, Embeddings, Defaults,
  Migration, Diagnostics and Approvals**, and each tab activates its matching
  section (with a matching heading).
- The first-run banner (`#onboarding`) is visible on a config with no
  providers or agent backends, has explanatory text, and its
  `#onboarding-open` action switches to the onboarding screen.
- The onboarding section has five steps, all five presets, an agent picker
  with options, the three embedding modes, and the apply action.
- The overview summary cards and the Agents screen cards render from the real
  `GET /api/v1/settings` payload.
- No uncaught page exceptions, no `console.error`/`console.assert` calls, and
  no browser log errors (the server answers `/favicon.ico` with 204).

## CI

`.github/workflows/settings-spa-smoke.yml` runs the deterministic
`spa_onboarding` gate, then detects Chrome. If the runner image has no Chrome,
it tries a non-blocking Chrome for Testing install. When a browser is available
it builds the smoke server, starts it on an ephemeral port, runs this harness
on `ubuntu-latest`, and uploads the artifacts. If Chrome is missing or the
fallback install fails, the browser steps are skipped with a workflow warning,
so a browser-install problem cannot block unrelated CI; the workflow is
intentionally separate from `ci.yml` and is not a required check.

## Failure triage

1. Read `result.json` → `failures`, then `console.txt` for page errors.
2. `dom.html` and `screenshot.png` show the rendered state at the end of the
   run.
3. If the server never published a URL, check its stdout for a bind error.
4. If Chrome cannot be found, install Chrome/Chromium or pass `CHROME_PATH`;
   in CI the fallback install runs first, and a failed install is a skip path,
   not a failure.
