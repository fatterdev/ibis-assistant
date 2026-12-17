"use strict";

/**
 * WQ-15 — shared webview shell.
 *
 * The sidebar Activity, the Operations panel and the Runtime view all render
 * the same `media/activity.js` bundle: the host sends a `mode` in the state
 * (`sidebar`, `operations`, `runtime`) and the renderer picks the layout. One
 * shell keeps the CSP, the nonce and the roots identical.
 */

const vscode = require("vscode");
const crypto = require("node:crypto");

/**
 * @param {vscode.Uri} extensionUri
 * @param {vscode.Webview} webview
 * @param {{ title?: string }} [options]
 * @returns {string}
 */
function webviewHtml(extensionUri, webview, options = {}) {
  const title = options.title || "Ibis Activity";
  const nonce = crypto.randomBytes(16).toString("base64");
  const styleUri = webview.asWebviewUri(
    vscode.Uri.joinPath(extensionUri, "media", "activity.css"),
  );
  const scriptUri = webview.asWebviewUri(
    vscode.Uri.joinPath(extensionUri, "media", "activity.js"),
  );
  const csp = [
    "default-src 'none'",
    `style-src ${webview.cspSource}`,
    `script-src 'nonce-${nonce}' ${webview.cspSource}`,
    `img-src ${webview.cspSource} data:`,
  ].join("; ");
  return `<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="UTF-8" />
  <meta http-equiv="Content-Security-Policy" content="${csp}" />
  <meta name="viewport" content="width=device-width, initial-scale=1.0" />
  <link rel="stylesheet" href="${styleUri}" />
  <title>${title}</title>
</head>
<body>
  <div id="app" aria-live="polite">
    <div class="empty">Loading Ibis activity…</div>
  </div>
  <div id="capture"></div>
  <div id="search"></div>
  <script nonce="${nonce}" src="${scriptUri}"></script>
</body>
</html>`;
}

module.exports = { webviewHtml };
