"use strict";

/**
 * WQ-15 — Activity WebviewView (sidebar, "at a glance").
 *
 * The sidebar is no longer the operations table: it shows Needs attention,
 * In progress, New discoveries and the product status strip, plus the
 * Workspace/onboarding section while the project is still unconfigured.
 * The full list lives in the Operations panel (`operations-view.js`), the
 * runtime detail in the Runtime view (`runtime-view.js`).
 *
 * The webview never talks to the runtime directly (no fetch, no MCP) and holds
 * no secrets.
 */

const vscode = require("vscode");
const { webviewHtml } = require("./webview-html");

const VIEW_ID = "ibis.activity";
const MODE = "sidebar";

class ActivityViewProvider {
  /**
   * @param {vscode.Uri} extensionUri
   * @param {{ onAction: (message: any) => Promise<void> | void, onVisibility?: (visible: boolean) => void }} api
   */
  constructor(extensionUri, api) {
    this.extensionUri = extensionUri;
    this.api = api;
    /** @type {vscode.WebviewView | undefined} */
    this.view = undefined;
    this.state = {
      view: MODE,
      connected: false,
      lastError: "",
      events: [],
      summary: { running: 0, queued: 0, failed: 0, total: 0 },
      pending: [],
      logSources: [],
      health: null,
      workspaceName: "",
      actor: "",
    };
    this.ready = false;
    this.visible = true;
  }

  /** @param {vscode.WebviewView} webviewView */
  resolveWebviewView(webviewView) {
    this.view = webviewView;
    webviewView.webview.options = {
      enableScripts: true,
      localResourceRoots: [vscode.Uri.joinPath(this.extensionUri, "media")],
    };
    webviewView.webview.html = webviewHtml(this.extensionUri, webviewView.webview, {
      title: "Ibis Activity",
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
    if (this.view) {
      this.view.webview.postMessage(message);
    }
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
 * @returns {ActivityViewProvider}
 */
function registerActivityView(context, api) {
  const provider = new ActivityViewProvider(context.extensionUri, api);
  context.subscriptions.push(
    vscode.window.registerWebviewViewProvider(VIEW_ID, provider, {
      webviewOptions: { retainContextWhenHidden: true },
    }),
  );
  return provider;
}

module.exports = { registerActivityView, ActivityViewProvider, VIEW_ID };
