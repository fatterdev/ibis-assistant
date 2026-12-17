"use strict";

/**
 * WQ-15 — Runtime view.
 *
 * The dedicated topology surface: server, MCP clients (grouped by actor →
 * client → session), database, AI providers, health and the session usage
 * contract. The sidebar keeps only the compact status strip.
 */

const vscode = require("vscode");
const { webviewHtml } = require("./webview-html");

const VIEW_ID = "ibis.runtime";
const MODE = "runtime";

class RuntimeViewProvider {
  /**
   * @param {vscode.Uri} extensionUri
   * @param {{ onAction: (message: any) => Promise<void> | void, onVisibility?: (visible: boolean) => void }} api
   */
  constructor(extensionUri, api) {
    this.extensionUri = extensionUri;
    this.api = api;
    /** @type {vscode.WebviewView | undefined} */
    this.view = undefined;
    this.state = {};
    this.ready = false;
    this.visible = false;
  }

  /** @param {vscode.WebviewView} webviewView */
  resolveWebviewView(webviewView) {
    this.view = webviewView;
    webviewView.webview.options = {
      enableScripts: true,
      localResourceRoots: [vscode.Uri.joinPath(this.extensionUri, "media")],
    };
    webviewView.webview.html = webviewHtml(this.extensionUri, webviewView.webview, {
      title: "Ibis Runtime",
    });
    webviewView.webview.onDidReceiveMessage((message) => {
      if (message && message.type === "ready") {
        this.push();
        return;
      }
      Promise.resolve(this.api.onAction(message)).catch(() => {});
    });
    webviewView.onDidChangeVisibility(() => {
      this.visible = webviewView.visible;
      if (this.visible) this.push();
      if (this.api.onVisibility) this.api.onVisibility(this.visible);
    });
    this.visible = webviewView.visible;
    if (this.api.onVisibility) this.api.onVisibility(this.visible);
    this.ready = true;
    this.push();
  }

  /** @param {Record<string, any>} state */
  update(state) {
    this.state = state;
    this.push();
  }

  /** @param {Record<string, any>} message */
  notify(message) {
    if (this.view) this.view.webview.postMessage(message);
  }

  push() {
    if (!this.view || !this.ready) return;
    if (this.state) {
      this.view.webview.postMessage({
        type: "state",
        state: { ...this.state, view: MODE },
      });
    }
  }
}

/**
 * @param {vscode.ExtensionContext} context
 * @param {{ onAction: (message: any) => Promise<void> | void, onVisibility?: (visible: boolean) => void }} api
 * @returns {RuntimeViewProvider}
 */
function registerRuntimeView(context, api) {
  const provider = new RuntimeViewProvider(context.extensionUri, api);
  context.subscriptions.push(
    vscode.window.registerWebviewViewProvider(VIEW_ID, provider, {
      webviewOptions: { retainContextWhenHidden: true },
    }),
  );
  return provider;
}

module.exports = { registerRuntimeView, RuntimeViewProvider, VIEW_ID };

